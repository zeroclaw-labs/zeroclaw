//! Execution primitives for config-owned cron preconditions.
//!
//! The declaration is resolved from the admitted config; callers own claim,
//! receipt verification, lifecycle admission, and result persistence.

use crate::i18n::get_required_cli_string;
use crate::security::SecurityPolicy;
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::time::{self, Duration};
use zeroclaw_config::policy::ShellTarget;
use zeroclaw_config::schema::{Config, CronPreHookDecl, RuntimeKind};

const MAX_STREAM_BYTES: usize = 4096;
const MAX_HOOK_SECONDS: u64 = 86_400;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PreconditionOutcome {
    Proceed,
    Skip(String),
    Failed(String),
}

/// The host constructs the native runtime itself. A caller-supplied adapter
/// must not impersonate native while launching work in an external runtime.
pub(crate) async fn evaluate(
    config: &Config,
    policy: &SecurityPolicy,
    hook: &CronPreHookDecl,
) -> PreconditionOutcome {
    let fail = |key| PreconditionOutcome::Failed(get_required_cli_string(key));
    let text = hook.command.trim();
    if text.is_empty() || hook.timeout_secs == 0 || hook.timeout_secs > MAX_HOOK_SECONDS {
        return fail("cron-pre-hook-invalid");
    }
    // Refuse runtime boundaries where we cannot contain the launched work.
    if config.runtime.kind != RuntimeKind::Native || !cfg!(unix) {
        return fail("cron-pre-hook-unsupported");
    }
    if !policy.can_act() || policy.is_rate_limited() {
        return fail("cron-pre-hook-denied");
    }
    let runtime = match crate::platform::create_runtime(&config.runtime) {
        Ok(runtime) => runtime,
        Err(_) => return fail("cron-pre-hook-runtime-failed"),
    };
    let shell = policy.command_shell(ShellTarget::of(runtime.as_ref(), None));
    if policy
        .validate_command_execution_in(text, false, shell)
        .is_err()
        || policy.forbidden_path_argument_in(text, shell).is_some()
    {
        return fail("cron-pre-hook-denied");
    }
    let mut process = match runtime.build_shell_command(text, &config.data_dir) {
        Ok(process) => process,
        Err(_) => return fail("cron-pre-hook-runtime-failed"),
    };
    if policy
        .confirm_built_shell(shell, process.as_std().get_program())
        .is_err()
    {
        return fail("cron-pre-hook-denied");
    }
    if !policy.record_action() {
        return fail("cron-pre-hook-denied");
    }
    process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    process.process_group(0);
    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(_) => return fail("cron-pre-hook-runtime-failed"),
    };
    let mut tree = ProcessTreeGuard::new(child.id());
    #[cfg(unix)]
    let Some(child_pid) = tree.pid() else {
        return fail("cron-pre-hook-runtime-failed");
    };
    #[cfg(all(unix, not(target_os = "linux")))]
    let _ = child_pid;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let deadline = time::Instant::now() + Duration::from_secs(hook.timeout_secs);
    // On Linux, observe exit without reaping while draining pipes. Keep the
    // child pid reserved until the owned process group has been signalled.
    #[cfg(target_os = "linux")]
    let result = time::timeout_at(deadline, async {
        let observe = async {
            wait_for_exit_without_reaping(child_pid)
                .await
                .map_err(|error| ("waitid", error))?;
            tree.kill_checked()
                .map_err(|error| ("kill_process_group", error))?;
            child.wait().await.map_err(|error| ("wait", error))
        };
        tokio::join!(
            read_capped(stdout.as_mut()),
            read_capped(stderr.as_mut()),
            observe
        )
    })
    .await;
    #[cfg(target_os = "linux")]
    let (out, err, status) = match result {
        Ok((Ok(out), Ok(err), Ok(status))) => (out, err, status),
        Ok((_, _, Err((phase, error)))) => return process_failure(phase, &error),
        Ok(_) => return fail("cron-pre-hook-runtime-failed"),
        Err(_) => return fail("cron-pre-hook-timeout"),
    };

    // Darwin CI reported collection failures for WNOWAIT plus Child::wait on
    // short-lived hooks. Retain process-group cancellation but use Tokio's
    // standard wait path rather than risking a recycled group identifier.
    #[cfg(not(target_os = "linux"))]
    let (out, err, status) = {
        let result = time::timeout_at(deadline, async {
            tokio::join!(read_capped(stdout.as_mut()), read_capped(stderr.as_mut()))
        })
        .await;
        let (out, err) = match result {
            Ok((Ok(out), Ok(err))) => (out, err),
            Ok(_) => return fail("cron-pre-hook-runtime-failed"),
            Err(_) => return fail("cron-pre-hook-timeout"),
        };
        let status = match time::timeout_at(deadline, child.wait()).await {
            Ok(Ok(status)) => {
                #[cfg(unix)]
                tree.disarm();
                status
            }
            Ok(Err(error)) => return process_failure("wait", &error),
            Err(_) => return fail("cron-pre-hook-timeout"),
        };
        (out, err, status)
    };
    match status.code() {
        Some(0) => PreconditionOutcome::Proceed,
        Some(10) => PreconditionOutcome::Skip(describe("cron-pre-hook-skip", out, err)),
        _ => PreconditionOutcome::Failed(describe("cron-pre-hook-failed", out, err)),
    }
}

async fn read_capped<R: AsyncRead + Unpin>(
    reader: Option<&mut R>,
) -> std::io::Result<(Vec<u8>, bool)> {
    let Some(reader) = reader else {
        return Ok((Vec::new(), false));
    };
    let mut output = Vec::new();
    let mut buf = [0u8; 4096];
    let mut truncated = false;
    loop {
        let count = reader.read(&mut buf).await?;
        if count == 0 {
            return Ok((output, truncated));
        }
        let kept = count.min(MAX_STREAM_BYTES.saturating_sub(output.len()));
        output.extend_from_slice(&buf[..kept]);
        truncated |= kept < count;
    }
}

fn describe(key: &str, stdout: (Vec<u8>, bool), stderr: (Vec<u8>, bool)) -> String {
    let mut result = format!(
        "{}\nstdout:\n{}\nstderr:\n{}",
        get_required_cli_string(key),
        String::from_utf8_lossy(&stdout.0).trim(),
        String::from_utf8_lossy(&stderr.0).trim()
    );
    if stdout.1 || stderr.1 {
        result.push_str(&format!(
            "\n{}",
            get_required_cli_string("cron-pre-hook-truncated")
        ));
    }
    result
}

fn process_failure(phase: &str, error: &std::io::Error) -> PreconditionOutcome {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"phase": phase, "error": error.to_string()})),
        "cron precondition subprocess failed"
    );
    PreconditionOutcome::Failed(get_required_cli_string("cron-pre-hook-runtime-failed"))
}

/// Poll waitid without consuming the child's status. Tokio never polls its
/// Child::wait until after this returns, so no other owner reaps this child.
#[cfg(target_os = "linux")]
async fn wait_for_exit_without_reaping(pid: libc::pid_t) -> std::io::Result<()> {
    loop {
        if check_exit_without_reaping(pid)? {
            return Ok(());
        }
        time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(target_os = "linux")]
fn check_exit_without_reaping(pid: libc::pid_t) -> std::io::Result<bool> {
    // SAFETY: zeroed siginfo_t is a valid output buffer for waitid.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: pid is the still-owned child, and info is writable. WNOWAIT
    // retains the child until our group cleanup is complete.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result == 0 {
        // SAFETY: waitid initialized info; si_pid is zero when WNOHANG
        // reports that the child has not exited.
        Ok(unsafe { info.si_pid() } != 0)
    } else {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(error)
        }
    }
}

#[cfg(unix)]
struct ProcessTreeGuard(Option<libc::pid_t>);
#[cfg(unix)]
impl ProcessTreeGuard {
    fn new(pid: Option<u32>) -> Self {
        Self(pid.and_then(|id| libc::pid_t::try_from(id).ok()))
    }
    fn pid(&self) -> Option<libc::pid_t> {
        self.0
    }
    #[cfg(not(target_os = "linux"))]
    fn disarm(&mut self) {
        self.0 = None;
    }
    fn kill_checked(&mut self) -> std::io::Result<()> {
        let Some(pgid) = self.0 else {
            return Err(std::io::Error::other("missing child process group"));
        };
        // SAFETY: the child has not been reaped and owns this process group.
        let result = unsafe { libc::killpg(pgid, libc::SIGKILL) };
        if result == 0 {
            self.0 = None;
            Ok(())
        } else {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                self.0 = None;
                Ok(())
            } else {
                Err(error)
            }
        }
    }
}
#[cfg(unix)]
impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        let _ = self.kill_checked();
    }
}

#[cfg(not(unix))]
struct ProcessTreeGuard;
#[cfg(not(unix))]
impl ProcessTreeGuard {
    fn new(_: Option<u32>) -> Self {
        Self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use zeroclaw_config::schema::{AliasedAgentConfig, RiskProfileConfig, RuntimeProfileConfig};

    fn fixture(tmp: &TempDir) -> (Config, SecurityPolicy) {
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config.risk_profiles.insert(
            "agent".into(),
            RiskProfileConfig {
                level: zeroclaw_config::policy::AutonomyLevel::Full,
                allowed_commands: vec!["*".into()],
                ..Default::default()
            },
        );
        config
            .runtime_profiles
            .insert("agent".into(), RuntimeProfileConfig::default());
        config.agents.insert(
            "agent".into(),
            AliasedAgentConfig {
                risk_profile: "agent".into(),
                runtime_profile: "agent".into(),
                ..Default::default()
            },
        );
        let policy = SecurityPolicy::for_agent(&config, "agent").unwrap();
        (config, policy)
    }

    fn hook(command: &str, timeout_secs: u64) -> CronPreHookDecl {
        CronPreHookDecl {
            command: command.into(),
            timeout_secs,
        }
    }

    #[tokio::test]
    async fn invalid_and_unsupported_gate_refuse_before_spawn() {
        let tmp = TempDir::new().unwrap();
        let (mut config, policy) = fixture(&tmp);
        assert!(matches!(
            evaluate(&config, &policy, &hook("", 30)).await,
            PreconditionOutcome::Failed(_)
        ));
        assert!(matches!(
            evaluate(&config, &policy, &hook("echo hi", 0)).await,
            PreconditionOutcome::Failed(_)
        ));
        assert!(matches!(
            evaluate(&config, &policy, &hook("echo hi", MAX_HOOK_SECONDS + 1)).await,
            PreconditionOutcome::Failed(_)
        ));
        config.runtime.kind = RuntimeKind::Docker;
        assert!(matches!(
            evaluate(&config, &policy, &hook("echo hi", 30)).await,
            PreconditionOutcome::Failed(_)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn successful_skip_and_failed_exit_are_distinct() {
        let tmp = TempDir::new().unwrap();
        let (config, policy) = fixture(&tmp);
        assert_eq!(
            evaluate(&config, &policy, &hook("true", 3)).await,
            PreconditionOutcome::Proceed
        );
        assert!(matches!(
            evaluate(&config, &policy, &hook("exit 10", 3)).await,
            PreconditionOutcome::Skip(_)
        ));
        assert!(matches!(
            evaluate(&config, &policy, &hook("exit 7", 3)).await,
            PreconditionOutcome::Failed(_)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn policy_denial_and_shared_action_budget_fail_closed() {
        let tmp = TempDir::new().unwrap();
        let (mut config, _) = fixture(&tmp);
        config
            .risk_profiles
            .get_mut("agent")
            .unwrap()
            .allowed_commands = vec!["echo".into()];
        let denied = SecurityPolicy::for_agent(&config, "agent").unwrap();
        assert!(matches!(
            evaluate(&config, &denied, &hook("true", 3)).await,
            PreconditionOutcome::Failed(_)
        ));
        config
            .risk_profiles
            .get_mut("agent")
            .unwrap()
            .allowed_commands = vec!["*".into()];
        let mut limited = SecurityPolicy::for_agent(&config, "agent").unwrap();
        limited.max_actions_per_hour = 1;
        assert_eq!(
            evaluate(&config, &limited, &hook("true", 3)).await,
            PreconditionOutcome::Proceed
        );
        assert!(matches!(
            evaluate(&config, &limited, &hook("true", 3)).await,
            PreconditionOutcome::Failed(_)
        ));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn completed_shell_cannot_leave_closed_pipe_child_running() {
        let tmp = TempDir::new().unwrap();
        let (config, mut policy) = fixture(&tmp);
        policy.workspace_dir = config.data_dir.clone();
        let command = "sh -c '(sleep 1; echo leaked > late-marker) >/dev/null 2>&1 & exit 0'";
        let result = evaluate(&config, &policy, &hook(command, 3)).await;
        assert_eq!(result, PreconditionOutcome::Proceed);
        time::sleep(Duration::from_millis(1400)).await;
        assert!(
            !config.data_dir.join("late-marker").exists(),
            "same-group child escaped successful hook cleanup"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn abandoning_gate_cancels_its_process_group() {
        let tmp = TempDir::new().unwrap();
        let (config, mut policy) = fixture(&tmp);
        policy.workspace_dir = config.data_dir.clone();
        let run_config = config.clone();
        let task = zeroclaw_spawn::spawn!(async move {
            evaluate(
                &run_config,
                &policy,
                &hook(
                    "sh -c 'echo ready > ready-marker; sleep 2; echo leaked > late-marker'",
                    10,
                ),
            )
            .await
        });
        time::timeout(Duration::from_secs(3), async {
            while !config.data_dir.join("ready-marker").exists() {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        time::sleep(Duration::from_millis(2300)).await;
        assert!(
            !config.data_dir.join("late-marker").exists(),
            "descendant escaped cancellation"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timed_out_gate_kills_a_child_before_it_can_write() {
        let tmp = TempDir::new().unwrap();
        let (config, mut policy) = fixture(&tmp);
        policy.workspace_dir = config.data_dir.clone();
        let command = "sh -c 'sleep 2; echo leaked > late-marker'";
        let outcome = evaluate(&config, &policy, &hook(command, 1)).await;
        assert_eq!(
            outcome,
            PreconditionOutcome::Failed(get_required_cli_string("cron-pre-hook-timeout"))
        );
        time::sleep(Duration::from_millis(1500)).await;
        assert!(
            !config.data_dir.join("late-marker").exists(),
            "descendant escaped timeout"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_is_bounded_and_output_is_capped() {
        let tmp = TempDir::new().unwrap();
        let (config, policy) = fixture(&tmp);
        let started = time::Instant::now();
        assert!(matches!(
            evaluate(&config, &policy, &hook("sleep 10", 1)).await,
            PreconditionOutcome::Failed(_)
        ));
        assert!(started.elapsed() < Duration::from_secs(4));
        let text = "x".repeat(MAX_STREAM_BYTES + 100);
        let mut reader = text.as_bytes();
        let (kept, truncated) = read_capped(Some(&mut reader)).await.unwrap();
        assert_eq!(kept.len(), MAX_STREAM_BYTES);
        assert!(truncated);
    }
}
