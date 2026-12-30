//! Optional task-owned SSH helper lifecycle; never private-key material.
use anyhow::{Context, Result};
use std::future::Future;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};

tokio::task_local! {
    static SSH_TASK: SshTask;
}

#[derive(Clone)]
pub struct SshTask {
    pub id: String,
    pub state_dir: String,
}

pub fn current() -> Option<SshTask> {
    SSH_TASK.try_with(Clone::clone).ok()
}

/// Restore an existing owner only for foreground work awaited by its parent.
/// This does not create a helper, transfer its lease or resolve credentials.
/// Detached/background jobs must establish their own task lifetime instead.
pub async fn scope_inherited<T>(task: Option<SshTask>, future: impl Future<Output = T>) -> T {
    match task {
        Some(task) => SSH_TASK.scope(task, future).await,
        None => future.await,
    }
}

struct Lease {
    input: Option<ChildStdin>,
    child: Child,
    stderr_reader: tokio::task::JoinHandle<()>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Closing this pipe is the authoritative end signal, including when
        // the enclosing future is dropped. Do not kill the cleanup broker.
        drop(self.input.take());
        // Detach the bounded stderr drain until EOF so cancellation does not
        // close its read end while the broker is still reporting cleanup.
    }
}

pub async fn scope<T>(
    future: std::pin::Pin<Box<dyn Future<Output = Result<T>> + Send + '_>>,
) -> Result<T> {
    scope_with_helper(std::env::var_os("ZEROCLAW_SSH_TASK_HELPER"), future).await
}

pub async fn scope_with_agent<T>(
    agent: Option<std::ffi::OsString>,
    future: std::pin::Pin<Box<dyn Future<Output = Result<T>> + Send + '_>>,
) -> Result<T> {
    scope_with_helper_and_agent(std::env::var_os("ZEROCLAW_SSH_TASK_HELPER"), agent, future).await
}

async fn scope_with_helper<T>(
    helper: Option<std::ffi::OsString>,
    future: std::pin::Pin<Box<dyn Future<Output = Result<T>> + Send + '_>>,
) -> Result<T> {
    scope_with_helper_and_agent(helper, None, future).await
}

async fn scope_with_helper_and_agent<T>(
    helper: Option<std::ffi::OsString>,
    agent: Option<std::ffi::OsString>,
    future: std::pin::Pin<Box<dyn Future<Output = Result<T>> + Send + '_>>,
) -> Result<T> {
    let Some(helper) = helper else {
        return future.await;
    };
    if current().is_some() {
        return future.await;
    }
    let task = uuid::Uuid::new_v4().simple().to_string();
    let mut command = Command::new(helper);
    if let Some(agent) = agent {
        command.env("SSH_AUTH_SOCK", agent);
    }
    let mut child = command
        .arg("--serve")
        .arg(&task)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context(crate::i18n::get_required_tool_string(
            "tool-ssh-task-start-failed",
        ))?;
    // Keep only the final 4 KiB, while draining continuously so a noisy helper
    // cannot block readiness or transport cleanup on a full stderr pipe.
    let tail = std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::VecDeque::new()));
    let captured = tail.clone();
    let mut stderr = child
        .stderr
        .take()
        .context(crate::i18n::get_required_tool_string(
            "tool-ssh-task-stderr-pipe",
        ))?;
    let stderr_reader = zeroclaw_spawn::spawn!(async move {
        let mut chunk = [0u8; 1024];
        loop {
            match stderr.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    let mut tail = captured.lock().await;
                    tail.extend(&chunk[..count]);
                    while tail.len() > 4096 {
                        tail.pop_front();
                    }
                }
            }
        }
    });
    let mut lease = Lease {
        input: child.stdin.take(),
        child,
        stderr_reader,
    };
    let readiness: Result<String> = async {
        let output = lease
            .child
            .stdout
            .take()
            .context(crate::i18n::get_required_tool_string(
                "tool-ssh-task-readiness-pipe",
            ))?;
        let mut reader = BufReader::new(output);
        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            reader.read_line(&mut line),
        )
        .await
        .context(crate::i18n::get_required_tool_string(
            "tool-ssh-task-readiness-timeout",
        ))??;
        let ready: serde_json::Value = serde_json::from_str(&line).context(
            crate::i18n::get_required_tool_string("tool-ssh-task-readiness-invalid"),
        )?;
        anyhow::ensure!(
            ready["ready"].as_bool() == Some(true),
            crate::i18n::get_required_tool_string("tool-ssh-task-readiness-failed")
        );
        let state_dir = ready["state_dir"]
            .as_str()
            .context(crate::i18n::get_required_tool_string(
                "tool-ssh-task-state-directory",
            ))?
            .to_string();
        Ok(state_dir)
    }
    .await;
    let state_dir = match readiness {
        Ok(state_dir) => state_dir,
        Err(error) => {
            drop(lease.input.take());
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(100),
                &mut lease.stderr_reader,
            )
            .await;
            let bytes: Vec<u8> = tail.lock().await.iter().copied().collect();
            if bytes.is_empty() {
                return Err(error);
            }
            return Err(error.context(String::from_utf8_lossy(&bytes).into_owned()));
        }
    };
    let result = SSH_TASK
        .scope(
            SshTask {
                id: task,
                state_dir,
            },
            future,
        )
        .await;
    drop(lease.input.take());
    match tokio::time::timeout(std::time::Duration::from_secs(10), lease.child.wait()).await {
        Ok(Ok(status)) if status.success() => {}
        Ok(Ok(status)) => zeroclaw_log::record!(
            WARN,
            zeroclaw_log::Event::new("ssh_task_cleanup_status", zeroclaw_log::Action::Note)
                .with_attrs(serde_json::json!({"status": status.to_string()})),
            "Task SSH cleanup helper exited unsuccessfully"
        ),
        Ok(Err(error)) => zeroclaw_log::record!(
            WARN,
            zeroclaw_log::Event::new("ssh_task_cleanup_failed", zeroclaw_log::Action::Note)
                .with_attrs(serde_json::json!({"error": error.to_string()})),
            "Task SSH cleanup wait failed"
        ),
        Err(_) => zeroclaw_log::record!(
            WARN,
            zeroclaw_log::Event::new("ssh_task_cleanup_timeout", zeroclaw_log::Action::Note),
            "Task SSH cleanup timed out"
        ),
    }
    result
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn helper(directory: &std::path::Path) -> std::path::PathBuf {
        let file = directory.join("helper");
        // Copy from a child process so this test process never holds the
        // executable open, and later rewrites stay on the per-test copy.
        let copied = std::process::Command::new("/bin/sh")
            .args(["-c", r#"cp "$1" "$2" && chmod 755 "$2""#, "sh"])
            .arg(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/ssh-task-helper.sh"),
            )
            .arg(&file)
            .status()
            .unwrap();
        assert!(copied.success(), "copy ssh task helper fixture");
        file
    }

    fn rewrite_helper(path: &std::path::Path, contents: &str) {
        let written = std::process::Command::new("/bin/sh")
            .args(["-c", r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#, "sh"])
            .arg(contents)
            .arg(path)
            .status()
            .unwrap();
        assert!(written.success(), "rewrite ssh task helper fixture");
    }

    #[tokio::test]
    async fn foreground_spawn_reuses_parent_owner_and_does_not_close_its_lease() {
        let directory = tempfile::tempdir().unwrap();
        let command = helper(directory.path());
        scope_with_helper_and_agent(
            Some(command.into_os_string()),
            Some("/synthetic/session-agent.sock".into()),
            Box::pin(async {
                let parent = current().unwrap();
                let mut workers = Vec::new();
                for _ in 0..2 {
                    let inherited = Some(parent.clone());
                    workers.push(zeroclaw_spawn::spawn!(async move {
                        assert!(current().is_none(), "Tokio does not inherit task locals");
                        scope_inherited(inherited, async { current().unwrap() }).await
                    }));
                }
                for worker in workers {
                    let child = worker.await.unwrap();
                    assert_eq!(child.id, parent.id);
                    assert_eq!(child.state_dir, parent.state_dir);
                }
                assert!(!directory.path().join("closed").exists());
                Ok(())
            }),
        )
        .await
        .unwrap();
        assert!(directory.path().join("closed").exists());
        assert!(current().is_none());
    }

    #[tokio::test]
    async fn session_agents_reach_the_broker_without_crossing_tasks() {
        let inherited = std::env::var_os("SSH_AUTH_SOCK");
        async fn run(agent: &'static str) {
            let directory = tempfile::tempdir().unwrap();
            let command = helper(directory.path());
            let marker = directory.path().join("agent");
            let source = std::fs::read_to_string(&command).unwrap();
            rewrite_helper(
                &command,
                &source.replace(
                    "cat >/dev/null",
                    &format!(
                        "printf '%s' \"$SSH_AUTH_SOCK\" > '{}'\ncat >/dev/null",
                        marker.display()
                    ),
                ),
            );
            scope_with_helper_and_agent(
                Some(command.into_os_string()),
                Some(agent.into()),
                Box::pin(async {
                    tokio::task::yield_now().await;
                    Ok(())
                }),
            )
            .await
            .unwrap();
            assert_eq!(std::fs::read_to_string(marker).unwrap(), agent);
        }
        tokio::join!(run("/session-a/agent.sock"), run("/session-b/agent.sock"));
        assert_eq!(std::env::var_os("SSH_AUTH_SOCK"), inherited);
    }

    #[tokio::test]
    async fn successful_and_failed_turns_close_the_helper() {
        for fail in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let command = helper(directory.path());
            let result = scope_with_helper(
                Some(command.into_os_string()),
                Box::pin(async move {
                    assert!(current().is_some());
                    if fail {
                        anyhow::bail!("operation failed");
                    }
                    Ok(())
                }),
            )
            .await;
            assert_eq!(result.is_err(), fail);
            assert!(directory.path().join("closed").exists());
            assert!(current().is_none());
        }
    }

    #[tokio::test]
    async fn cleanup_failure_preserves_the_turn_result() {
        for fail in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let command = helper(directory.path());
            let source = std::fs::read_to_string(&command).unwrap();
            rewrite_helper(&command, &format!("{source}\nexit 7\n"));
            let result = scope_with_helper(
                Some(command.into_os_string()),
                Box::pin(async move {
                    if fail {
                        anyhow::bail!("original turn failure");
                    }
                    Ok(42)
                }),
            )
            .await;
            if fail {
                assert_eq!(result.unwrap_err().to_string(), "original turn failure");
            } else {
                assert_eq!(result.unwrap(), 42);
            }
        }
    }

    #[tokio::test]
    async fn cleanup_timeout_preserves_a_successful_turn() {
        let directory = tempfile::tempdir().unwrap();
        let command = helper(directory.path());
        let source = std::fs::read_to_string(&command).unwrap();
        rewrite_helper(
            &command,
            &source.replace("cat >/dev/null", "cat >/dev/null\nsleep 11"),
        );
        let result = scope_with_helper(Some(command.into_os_string()), Box::pin(async { Ok(42) }))
            .await
            .unwrap();
        assert_eq!(result, 42);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !directory.path().join("closed").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn readiness_failure_reports_only_a_bounded_stderr_tail() {
        let directory = tempfile::tempdir().unwrap();
        let command = directory.path().join("helper");
        std::os::unix::fs::symlink(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/ssh-task-helper-stderr-tail.sh"),
            &command,
        )
        .unwrap();
        let error = scope_with_helper(Some(command.into_os_string()), Box::pin(async { Ok(()) }))
            .await
            .unwrap_err();
        let diagnostic = format!("{error:#}");
        assert!(diagnostic.contains("diagnostic-tail"));
        assert!(!diagnostic.contains("discarded-prefix"));
        assert!(diagnostic.len() < 4600);
    }

    #[tokio::test]
    async fn cancelling_the_owner_closes_the_helper_pipe() {
        let directory = tempfile::tempdir().unwrap();
        let command = helper(directory.path());
        let (started, ready) = tokio::sync::oneshot::channel();
        let owner = zeroclaw_spawn::spawn!(async move {
            scope_with_helper(
                Some(command.into_os_string()),
                Box::pin(async move {
                    started.send(()).unwrap();
                    std::future::pending::<Result<()>>().await
                }),
            )
            .await
        });
        ready.await.unwrap();
        owner.abort();
        let _ = owner.await;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !directory.path().join("closed").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
}
