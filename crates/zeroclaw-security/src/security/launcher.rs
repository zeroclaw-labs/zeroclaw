//! Ask a sandbox launcher about itself, for a limited time.

use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// How long a launcher has to answer `--version` or `--help`. Either takes
/// milliseconds, so one that is silent for this long is stuck, not slow.
const ANSWER_LIMIT: Duration = Duration::from_secs(10);

#[cfg(test)]
thread_local! {
    /// A shorter limit for the launchers a test asks on its own thread.
    pub(super) static TEST_LIMIT: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
    /// Whether this process has no thread left to read an answer with.
    pub(super) static TEST_NO_READERS: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// Whether reading an answer fails before its end.
    pub(super) static TEST_CUT_SHORT: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

fn answer_limit() -> Duration {
    #[cfg(test)]
    if let Some(limit) = TEST_LIMIT.get() {
        return limit;
    }
    ANSWER_LIMIT
}

/// The kind of an error that [`unheard`] recognizes.
const UNHEARD: io::ErrorKind = io::ErrorKind::TimedOut;

/// Whether an error from [`output`] says nothing about the launcher: it did
/// not answer in time or was killed before it could, or this process could not
/// start it or read all of its answer, for want of a file descriptor, a thread
/// or the launcher's interpreter for example. A caller must not take such a
/// launcher for a missing one, because the fallback for a missing backend is no
/// sandbox at all.
pub(super) fn unheard(error: &io::Error) -> bool {
    error.kind() == UNHEARD
}

/// [`Command::output`] for a launcher that may never answer. One that is out
/// of time is killed, together with the programs it started. Unless the error
/// is [`unheard`], the launcher was given by name and there is none.
pub(super) fn output(command: &mut Command) -> io::Result<Output> {
    let not_heard = |error| io::Error::new(UNHEARD, error);
    let limit = answer_limit();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A launcher can be a script that waits for another program. In a process
    // group of their own, both can be killed.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    // Unix callers have looked the launcher up and pass its path. On Windows
    // they pass its name, and starting it is what looks it up.
    let by_name = !Path::new(command.get_program()).is_absolute();
    let mut child = command.spawn().map_err(|error| match error.kind() {
        io::ErrorKind::NotFound if by_name => error,
        _ => not_heard(error),
    })?;
    let answer = answer_within(&mut child, limit);
    if answer.is_err() {
        kill(&mut child);
    }
    let answer = answer.map_err(not_heard)?;
    // Ended by a signal, it may have had more to say. The two codes are not its
    // own: `env`, a shell or the loader ends with them when it cannot start
    // what a script names or load a library.
    if matches!(answer.status.code(), None | Some(126 | 127)) {
        return Err(not_heard(io::Error::other(answer.status.to_string())));
    }
    Ok(answer)
}

fn answer_within(child: &mut Child, limit: Duration) -> io::Result<Output> {
    let deadline = Instant::now() + limit;
    let left = || deadline.saturating_duration_since(Instant::now());
    let out_of_time = || {
        io::Error::other(zeroclaw_i18n::get_required_cli_string_with_args(
            "cli-security-sandbox-launcher-silent",
            &[("seconds", &limit.as_secs().to_string())],
        ))
    };
    let stdout = read_to_end(child.stdout.take())?;
    let stderr = read_to_end(child.stderr.take())?;
    let stdout = stdout.recv_timeout(left()).map_err(|_| out_of_time())??;
    let stderr = stderr.recv_timeout(left()).map_err(|_| out_of_time())??;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Output {
                status,
                stdout,
                stderr,
            });
        }
        if left().is_zero() {
            return Err(out_of_time());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Read a pipe on a thread of its own, so that neither pipe can fill up while
/// the other is read, and so that the wait for them can end.
fn read_to_end(
    pipe: Option<impl Read + Send + 'static>,
) -> io::Result<Receiver<io::Result<Vec<u8>>>> {
    #[cfg(test)]
    if TEST_NO_READERS.get() {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    #[cfg(test)]
    let cut_short = TEST_CUT_SHORT.get();
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("sandbox-launcher-output".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let read = pipe.map_or(Ok(0), |mut pipe| pipe.read_to_end(&mut bytes));
            #[cfg(test)]
            let read = if cut_short {
                read.and(Err(io::ErrorKind::BrokenPipe.into()))
            } else {
                read
            };
            let _ = sender.send(read.map(|_| bytes));
        })?;
    Ok(receiver)
}

fn kill(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(group) = i32::try_from(child.id()) {
        // SAFETY: `kill` reads no memory of ours. The child leads this group
        // and has not been reaped, so the ID cannot belong to another one.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A launcher that has a path was found, so it is there even if it does
    /// not start.
    #[test]
    fn only_a_launcher_given_by_name_can_be_missing() {
        let name = "no-such-sandbox-launcher";
        let by_name = output(&mut Command::new(name)).unwrap_err();
        assert_eq!(by_name.kind(), io::ErrorKind::NotFound);
        assert!(!unheard(&by_name));

        let folder = tempfile::tempdir().unwrap();
        let by_path = output(&mut Command::new(folder.path().join(name))).unwrap_err();
        assert!(unheard(&by_path), "{by_path}");
    }

    #[cfg(unix)]
    #[test]
    fn an_answer_is_read_from_both_streams() {
        // More than a pipe holds on each, so neither can wait for the other.
        let answer = output(Command::new("/bin/sh").args([
            "-c",
            "head -c 200000 /dev/zero; head -c 200000 /dev/zero >&2; exit 3",
        ]))
        .unwrap();
        assert_eq!(answer.status.code(), Some(3));
        assert_eq!(answer.stdout.len(), 200_000);
        assert_eq!(answer.stderr.len(), 200_000);
    }

    /// The launcher can be a script, and what never ends a program it started,
    /// whether the script waits for that program or has already ended itself.
    #[cfg(unix)]
    #[test]
    fn a_silent_launcher_is_killed_with_the_programs_it_started() {
        std::thread::scope(|scope| {
            for ending in ["wait", "exit 0"] {
                scope.spawn(move || {
                    TEST_LIMIT.set(Some(Duration::from_secs(2)));
                    let dir = tempfile::tempdir().unwrap();
                    let started = Instant::now();
                    let error = output(
                        Command::new("/bin/sh")
                            .args(["-c", &format!("sleep 60 & echo $$ $! > pids; {ending}")])
                            .current_dir(dir.path()),
                    )
                    .unwrap_err();
                    assert!(unheard(&error), "{ending}: {error}");
                    assert!(started.elapsed() < Duration::from_secs(30), "{ending}");
                    let pids = std::fs::read_to_string(dir.path().join("pids")).unwrap();
                    let pids: Vec<i32> = pids
                        .split_whitespace()
                        .map(|pid| pid.parse().unwrap())
                        .collect();
                    assert_eq!(pids.len(), 2, "{ending}");
                    for pid in pids {
                        // SAFETY: signal 0 only asks whether the process exists.
                        while unsafe { libc::kill(pid, 0) } == 0 {
                            assert!(
                                started.elapsed() < Duration::from_secs(30),
                                "{ending}: process {pid} outlived the launcher"
                            );
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
                });
            }
        });
    }
}
