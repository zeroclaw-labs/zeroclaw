//! Child lifecycle and bounded byte capture for prepared tool commands.

use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;

/// Maximum bytes retained per stream.
pub const MAX_OUTPUT_BYTES: usize = 1_048_576;
const POST_EXIT_DRAIN: Duration = Duration::from_millis(250);

/// Drop guard that SIGKILLs the child's process group on cancel/timeout paths.
/// Disarmed after `child.wait()` returns so it never signals a recycled PID.
#[cfg(unix)]
struct ChildGroupGuard {
    pgid: std::sync::atomic::AtomicI32,
}

#[cfg(unix)]
impl ChildGroupGuard {
    fn new(child_pid: Option<u32>) -> Self {
        let pgid = child_pid.and_then(|p| i32::try_from(p).ok()).unwrap_or(0);
        Self {
            pgid: std::sync::atomic::AtomicI32::new(pgid),
        }
    }

    fn disarm(&self) {
        self.pgid.store(0, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(unix)]
impl Drop for ChildGroupGuard {
    fn drop(&mut self) {
        let pgid = self.pgid.load(std::sync::atomic::Ordering::Acquire);
        if pgid <= 0 {
            return;
        }
        // Keep the shell supervisor's existing event name across the crate move.
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(
                "zeroclaw_runtime::tools::shell",
                ::zeroclaw_log::Action::Kill
            )
            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
            .with_attrs(::serde_json::json!({ "pgid": pgid, "signal": "SIGKILL" })),
            "shell tool reaping child process group"
        );
        // SAFETY: `pgid` was published only after the spawned child created
        // its own process group; a negative PID targets that group, and this
        // best-effort signal call passes no pointers.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct CapturedStream {
    pub bytes: Vec<u8>,
    /// Bytes were discarded because the stream exceeded the capture limit.
    pub truncated: bool,
    /// The drain reached EOF, independently of whether it hit the limit.
    pub complete: bool,
}

#[derive(Debug)]
pub struct ProcessOutput {
    pub status: ExitStatus,
    pub stdout: CapturedStream,
    pub stderr: CapturedStream,
}

#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    #[error("Failed to spawn command: {0}")]
    Spawn(#[source] std::io::Error),
    #[error("Failed to execute command: {0}")]
    Wait(#[source] std::io::Error),
    #[error("Command timed out after {0}s and was killed")]
    TimedOut(u64),
}

/// Run a command after the caller has admitted it, applied its sandbox and set
/// its environment. This helper neither constructs the invocation nor grants it.
pub async fn run_bounded(
    mut cmd: tokio::process::Command,
    timeout_secs: u64,
) -> Result<ProcessOutput, ProcessError> {
    // A process group alone still inherits the daemon's controlling terminal.
    // A new session detaches it and gives ChildGroupGuard the same child-owned PGID.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        // SAFETY: setsid is async-signal-safe; the post-fork hook takes no
        // locks and allocates nothing before exec.
        unsafe {
            cmd.as_std_mut().pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    cmd.kill_on_drop(true);
    // `output()` pipes stdio implicitly; `spawn()` does not.
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.stdin(std::process::Stdio::null());

    let mut child = cmd.spawn().map_err(ProcessError::Spawn)?;

    #[cfg(unix)]
    let group_guard = ChildGroupGuard::new(child.id());

    let stdout_handle = child.stdout.take();
    let stderr_handle = child.stderr.take();

    let stdout_drain = spawn_drain(stdout_handle, MAX_OUTPUT_BYTES);
    let stderr_drain = spawn_drain(stderr_handle, MAX_OUTPUT_BYTES);

    match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()).await {
        Ok(Ok(status)) => {
            #[cfg(unix)]
            group_guard.disarm();
            let (stdout, stderr) =
                tokio::join!(finish_drain(stdout_drain), finish_drain(stderr_drain));

            Ok(ProcessOutput {
                status,
                stdout,
                stderr,
            })
        }
        Ok(Err(e)) => {
            tokio::join!(abort_drain(stdout_drain), abort_drain(stderr_drain));
            Err(ProcessError::Wait(e))
        }
        Err(_) => {
            let _ = child.start_kill();
            tokio::join!(abort_drain(stdout_drain), abort_drain(stderr_drain));
            Err(ProcessError::TimedOut(timeout_secs))
        }
    }
}

struct DrainHandle {
    task: tokio::task::JoinHandle<()>,
    output: Arc<std::sync::Mutex<CapturedStream>>,
}

fn spawn_drain<R>(reader: Option<R>, cap: usize) -> DrainHandle
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let output = Arc::new(std::sync::Mutex::new(CapturedStream::default()));
    let shared = Arc::clone(&output);
    let task = zeroclaw_spawn::spawn!(async move {
        drain_capped_into(reader, cap, shared).await;
    });
    DrainHandle { task, output }
}

async fn finish_drain(mut drain: DrainHandle) -> CapturedStream {
    if tokio::time::timeout(POST_EXIT_DRAIN, &mut drain.task)
        .await
        .is_err()
    {
        drain.task.abort();
        let _ = drain.task.await;
    }

    drain
        .output
        .lock()
        .map(|output| output.clone())
        .unwrap_or_default()
}

async fn abort_drain(drain: DrainHandle) {
    drain.task.abort();
    let _ = drain.task.await;
}

async fn drain_capped_into<R>(
    reader: Option<R>,
    cap: usize,
    output: Arc<std::sync::Mutex<CapturedStream>>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let Some(mut reader) = reader else {
        if let Ok(mut capture) = output.lock() {
            capture.complete = true;
        }
        return;
    };
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => {
                if let Ok(mut capture) = output.lock() {
                    capture.complete = true;
                }
                break;
            }
            Ok(n) => {
                let Ok(mut capture) = output.lock() else {
                    break;
                };
                let remaining = cap.saturating_sub(capture.bytes.len());
                if remaining > 0 {
                    let take = n.min(remaining);
                    capture.bytes.extend_from_slice(&chunk[..take]);
                    capture.truncated |= take < n;
                } else {
                    capture.truncated = true;
                }
            }
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn read_error_keeps_partial_bytes_without_marking_them_truncated() {
        let reader = tokio_test::io::Builder::new()
            .read(b"prefix")
            .read_error(std::io::Error::other("injected read failure"))
            .build();
        let capture = finish_drain(spawn_drain(Some(reader), MAX_OUTPUT_BYTES)).await;
        assert_eq!(capture.bytes, b"prefix");
        assert!(!capture.complete);
        assert!(!capture.truncated);
    }
}
