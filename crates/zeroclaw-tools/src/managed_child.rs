use std::io;
use std::process::ExitStatus;
#[cfg(unix)]
use std::time::Duration;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

/// Owns the direct child and, on Unix, its process group. No caller can reap
/// the leader independently of this owner: its unreaped PID pins the group
/// number until we've finished signalling the group.
pub(crate) struct ManagedChild {
    child: Child,
    #[cfg(unix)]
    group_owned: bool,
}

impl ManagedChild {
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        #[cfg(unix)]
        command.process_group(0);
        Ok(Self {
            child: command.kill_on_drop(true).spawn()?,
            #[cfg(unix)]
            group_owned: true,
        })
    }

    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub(crate) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        #[cfg(unix)]
        if self.group_owned
            && let Some(pid) = self.child.id()
        {
            match exited_without_reaping(pid) {
                Ok(false) => return Ok(None),
                Ok(true) => self.kill_group_with(true)?,
                Err(error) => {
                    // If the child is no longer ours (ECHILD), its numeric
                    // group ID is no longer safe to signal, even on drop.
                    if error.raw_os_error() == Some(libc::ECHILD) {
                        self.group_owned = false;
                    }
                    return Err(error);
                }
            }
        }
        self.child.try_wait()
    }

    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        #[cfg(unix)]
        while self.group_owned {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.child.wait().await
    }

    pub(crate) fn start_kill(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        self.kill_group()?;
        self.child.start_kill()
    }

    #[cfg(unix)]
    fn kill_group(&mut self) -> io::Result<()> {
        self.kill_group_with(false)
    }

    #[cfg(unix)]
    fn kill_group_with(&mut self, leader_known_exited: bool) -> io::Result<()> {
        if !self.group_owned {
            return Ok(());
        }
        self.group_owned = false;
        let Some(pid) = self.child.id() else {
            return Ok(());
        };
        let pgid = i32::try_from(pid).map_err(io::Error::other)?;
        // SAFETY: process_group(0) made this child the leader and this owner
        // hasn't reaped it. No pointers are passed to kill.
        if unsafe { libc::kill(-pgid, libc::SIGKILL) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        let leader_exited = leader_known_exited || exited_without_reaping(pid).unwrap_or(false);
        if is_ignorable_group_kill_error(&error, leader_exited) {
            Ok(())
        } else {
            Err(error)
        }
    }
}

#[cfg(unix)]
impl Drop for ManagedChild {
    fn drop(&mut self) {
        // Runs before dropping the Tokio child (which kills/reaps the leader
        // on cancellation), never after giving up the PID reservation.
        let _ = self.kill_group();
    }
}

#[cfg(unix)]
fn exited_without_reaping(pid: u32) -> io::Result<bool> {
    loop {
        // SAFETY: a zeroed siginfo_t is a valid waitid output buffer; on
        // systems that leave it unchanged for WNOHANG, si_pid stays zero.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: info is writable and pid names the child held by the caller.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            )
        };
        if result == 0 {
            // SAFETY: waitid either filled its child-status fields or left
            // the zeroed buffer unchanged because no child exit was ready.
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Whether a `kill(-pgid, SIGKILL)` failure means there is no live signalable
/// process left in the owned group.
///
/// - `ESRCH`: the process group is already empty on every Unix.
/// - `EPERM` when the group leader has already exited: on macOS/BSD (XNU
///   `killpg1`), signalling a process group whose only remaining member is an
///   unreaped zombie leader returns `EPERM` instead of `ESRCH` or `0`.
#[cfg(unix)]
fn is_ignorable_group_kill_error(error: &io::Error, leader_exited: bool) -> bool {
    match error.raw_os_error() {
        Some(libc::ESRCH) => true,
        Some(libc::EPERM) if leader_exited => true,
        _ => false,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn group_kill_ignores_esrch_and_zombie_leader_eperm_only() {
        let esrch = io::Error::from_raw_os_error(libc::ESRCH);
        assert!(is_ignorable_group_kill_error(&esrch, false));
        assert!(is_ignorable_group_kill_error(&esrch, true));

        let eperm = io::Error::from_raw_os_error(libc::EPERM);
        assert!(!is_ignorable_group_kill_error(&eperm, false));
        assert!(is_ignorable_group_kill_error(&eperm, true));

        let einval = io::Error::from_raw_os_error(libc::EINVAL);
        assert!(!is_ignorable_group_kill_error(&einval, true));
    }

    #[tokio::test]
    async fn wait_succeeds_after_normal_exit_without_descendants() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exit 0"]);
        let mut child = ManagedChild::spawn(&mut cmd).expect("spawn child");
        let status = child.wait().await.expect("reap normally exited child");
        assert!(status.success(), "expected exit status 0, got {status}");
    }
}
