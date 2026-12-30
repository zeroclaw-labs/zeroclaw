use crate::platform::RuntimeAdapter;
use crate::security::SecurityPolicy;
use crate::security::traits::Sandbox;
use crate::tools::shell_env::{ForwardedEnvironment, SAFE_SHELL_ENV_VARS};
use async_trait::async_trait;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::sync::Arc;
use std::time::Duration;
use zeroclaw_api::platform::is_android;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult, with_ephemeral_workspace_warning};
use zeroclaw_config::policy::ShellTarget;

/// Maximum output size in bytes (1MB).
const MAX_OUTPUT_BYTES: usize = 1_048_576;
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
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Kill)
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

/// Shell command execution tool with sandboxing
pub struct ShellTool {
    security: Arc<SecurityPolicy>,
    runtime: Arc<dyn RuntimeAdapter>,
    sandbox: Arc<dyn Sandbox>,
    timeout_secs: u64,
    /// Environment forwarded from the connected TUI client. When set, these
    /// vars are overlaid on top of the safe-env snapshot, letting the user's
    /// real shell environment (PATH, credentials, etc.) reach subprocesses
    /// even though the daemon itself may have a stripped-down env.
    ///
    /// Immutable for the session incarnation. The same Arc is held by the
    /// Agent and RpcSession, so admission and subprocess execution inspect
    /// one map throughout that incarnation.
    tui_env: Option<ForwardedEnvironment>,
    persistent_writes: bool,
}

impl ShellTool {
    pub fn new(security: Arc<SecurityPolicy>, runtime: Arc<dyn RuntimeAdapter>) -> Self {
        let timeout_secs = security.shell_timeout_secs;
        Self {
            security,
            runtime,
            sandbox: Arc::new(crate::security::NoopSandbox),
            timeout_secs,
            tui_env: None,
            persistent_writes: true,
        }
    }

    pub fn new_with_sandbox(
        security: Arc<SecurityPolicy>,
        runtime: Arc<dyn RuntimeAdapter>,
        sandbox: Arc<dyn Sandbox>,
    ) -> Self {
        let timeout_secs = security.shell_timeout_secs;
        Self {
            security,
            runtime,
            sandbox,
            timeout_secs,
            tui_env: None,
            persistent_writes: true,
        }
    }

    pub fn with_persistent_writes(mut self, persistent: bool) -> Self {
        self.persistent_writes = persistent;
        self
    }

    /// Override the command execution timeout (in seconds).
    pub fn with_timeout_secs(mut self, secs: u64) -> Self {
        self.timeout_secs = secs;
        self
    }

    /// Overlay the TUI client's environment on top of the safe-env snapshot.
    /// Pass `Some(env)` to enable forwarding; `None` is a no-op (same as not
    /// calling this method at all).
    pub fn with_tui_env(mut self, env: Option<HashMap<String, String>>) -> Self {
        self.tui_env = env.map(Arc::new);
        self
    }

    /// Install an already-shared [`ForwardedEnvironment`] handle. Callers that
    /// also hand the same `Arc` to the `Agent`/RPC session use this so the
    /// tool, the agent and admission all observe one immutable map.
    pub(crate) fn with_shared_tui_env(mut self, env: Option<ForwardedEnvironment>) -> Self {
        self.tui_env = env;
        self
    }
}

fn decode_output(bytes: &[u8]) -> String {
    super::shell_output::decode_shell_output(bytes)
}

fn decode_truncated_output(bytes: &[u8]) -> String {
    super::shell_output::decode_truncated_shell_output(bytes)
}

fn is_valid_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn collect_allowed_shell_env_vars(security: &SecurityPolicy) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for key in SAFE_SHELL_ENV_VARS
        .iter()
        .copied()
        .chain(security.shell_env_passthrough.iter().map(|s| s.as_str()))
    {
        let candidate = key.trim();
        if candidate.is_empty() || !is_valid_env_var_name(candidate) {
            continue;
        }
        if seen.insert(candidate.to_string()) {
            out.push(candidate.to_string());
        }
    }
    out
}

/// Name of the environment variable that carries the in-flight session ID
/// into shell tools.
pub(crate) const SESSION_ID_ENV_VAR: &str = "ZEROCLAW_SESSION_ID";

fn get_session_id() -> Option<String> {
    zeroclaw_api::TOOL_LOOP_SESSION_ID
        .try_with(Clone::clone)
        .ok()
        .flatten()
        .filter(|session_id| !session_id.is_empty())
}

#[async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Execute a shell command in the workspace directory"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        // Keep `approved` out of the model-facing schema. The agent runtime
        // injects it via `set_runtime_approved_arg` after the operator gate;
        // exposing it made models emit a value that looked like it controlled
        // approval.
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The shell command to execute"
                }
            },
            "required": ["command"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let command = args
            .get("command")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "command"})),
                    "tool argument validation failed"
                );

                anyhow::Error::msg("Missing 'command' parameter")
            })?;
        let approved = args
            .get("approved")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // The forwarded map is immutable for the session incarnation, so the
        // policy's choice of grammar, launcher resolution and the child
        // process all read the same `PATH`.
        let tui_env_snapshot = self.tui_env.as_ref();
        let effective_path = tui_env_snapshot
            .and_then(|env| env.get("PATH"))
            .map(OsStr::new);
        // The policy reads the command in the grammar of the program this
        // runtime will resolve on that `PATH`. Nothing is built until the
        // policy accepts the command.
        let shell = self
            .security
            .command_shell(ShellTarget::of(self.runtime.as_ref(), effective_path));

        match self
            .security
            .validate_command_execution_in(command, approved, shell)
        {
            Ok(_) => {}
            Err(reason) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(reason),
                });
            }
        }

        // Own the workspace-resolving forbidden-path scan here, dialect-aware,
        // rather than relying on an outer generic path guard that defaults to
        // POSIX. This keeps symlink-escape hardening while allowing cmd.exe's
        // null device only on the native Windows execution path.
        if let Some(path) = self
            .security
            .forbidden_workspace_path_argument_in(command, shell)
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Path blocked by security policy: {path}")),
            });
        }

        // Execute with timeout to prevent hanging commands.
        // Clear the environment to prevent leaking API keys and other secrets
        // (CWE-200), then re-add only safe, functional variables.
        let mut cmd = match self.runtime.build_shell_command_with_effective_path(
            command,
            &self.security.workspace_dir,
            effective_path,
        ) {
            Ok(cmd) => cmd,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(super::runtime_command_error::format_runtime_command_error(
                        &e,
                    )),
                });
            }
        };

        // Hold the built program to the grammar the command was checked in,
        // before a host sandbox replaces it with its own launcher.
        if let Err(reason) = self
            .security
            .confirm_built_shell(shell, cmd.as_std().get_program())
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(reason),
            });
        }

        // Apply sandbox wrapping before execution.
        // The Sandbox trait operates on std::process::Command, so use as_std_mut
        // to get a mutable reference to the underlying command.
        self.sandbox
            .wrap_shell_command(cmd.as_std_mut(), self.runtime.shell_program())
            .map_err(|e| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "shell tool: sandbox wrap_command failed"
                );
                anyhow::Error::msg(format!("Sandbox error: {e}"))
            })?;

        cmd.env_clear();

        for var in collect_allowed_shell_env_vars(&self.security) {
            if let Ok(val) = std::env::var(&var) {
                cmd.env(&var, val);
            }
        }

        // Injected after env_clear so it survives; absent when the turn is unscoped.
        if let Some(session_id) = get_session_id() {
            cmd.env(SESSION_ID_ENV_VAR, session_id);
        }

        // Overlay TUI env on top of the safe-env snapshot. TUI vars win on
        // conflict — the user's real PATH etc. should take precedence over
        // whatever the daemon process inherited.
        if let Some(tui_env) = tui_env_snapshot {
            for (k, v) in tui_env.iter() {
                cmd.env(k, v);
            }
        }

        // Android: platform tools (sh, getprop, am, dumpsys, content, pm, ...)
        // live in /system/bin and /system/xbin. The cleared+rebuilt PATH above
        // may omit them, leaving the shell unable to resolve any platform tool.
        // Detect Android at runtime (works for bionic and musl builds).
        if is_android() {
            let ambient = std::env::var("PATH").unwrap_or_default();
            let tui_path = tui_env_snapshot
                .and_then(|env| env.get("PATH"))
                .map(String::as_str);
            cmd.env("PATH", android_child_path(tui_path, &ambient));
        }

        let timeout_secs = self.timeout_secs;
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

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Failed to spawn command: {e}")),
                });
            }
        };

        #[cfg(unix)]
        let group_guard = ChildGroupGuard::new(child.id());

        if let Some(observer) = zeroclaw_api::session_events::capture::current_tool_observation() {
            use zeroclaw_api::session_events::*;
            let evidence =
                PayloadRecord::json("session.evidence/v1", &json!({"process_id":child.id()}))?;
            let observation = PayloadRecord::json(
                "session.tool-observation/v1",
                &ToolObservationPayload {
                    operations: vec![ToolObservation::ProcessStarted {
                        origin: ObservationOrigin::RegisteredTool,
                        execution_evidence_ref: StoredPayloadRef::from(&evidence),
                    }],
                },
            )?;
            observer
                .observe(
                    EventData::ToolEffectProgressObserved {
                        observation_ref: StoredPayloadRef::from(&observation),
                    },
                    vec![evidence, observation],
                )
                .await?;
        }

        let stdout_handle = child.stdout.take();
        let stderr_handle = child.stderr.take();
        let (capture_failures, mut failure_notifications) = tokio::sync::mpsc::channel(2);

        let stdout_drain = spawn_drain(
            stdout_handle,
            MAX_OUTPUT_BYTES,
            zeroclaw_api::session_events::OutputStream::Stdout,
            capture_failures.clone(),
        );
        let stderr_drain = spawn_drain(
            stderr_handle,
            MAX_OUTPUT_BYTES,
            zeroclaw_api::session_events::OutputStream::Stderr,
            capture_failures,
        );

        let wait = tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()) => result,
            Some(()) = failure_notifications.recv() => {
                child.start_kill()?;
                tokio::join!(abort_drain(stdout_drain), abort_drain(stderr_drain));
                anyhow::bail!("shell_output_capture_failed");
            }
        };
        let mut result = match wait {
            Ok(Ok(status)) => {
                #[cfg(unix)]
                group_guard.disarm();
                let (stdout_capture, stderr_capture) =
                    tokio::join!(finish_drain(stdout_drain), finish_drain(stderr_drain));
                let stdout_capture = stdout_capture?;
                let stderr_capture = stderr_capture?;

                let mut stdout = decode_capture(&stdout_capture);
                let mut stderr = decode_capture(&stderr_capture);

                if stdout_capture.truncated || stdout.len() > MAX_OUTPUT_BYTES {
                    append_truncation_marker(&mut stdout, "\n... [output truncated at 1MB]");
                }
                if stderr_capture.truncated || stderr.len() > MAX_OUTPUT_BYTES {
                    append_truncation_marker(&mut stderr, "\n... [stderr truncated at 1MB]");
                }

                let success = status.success();
                // On failure, put the exit status plus stderr (or stdout if
                // stderr is empty) into `error`. Leaving `error` empty made
                // run logs show `"error":""` and hid the command's diagnostic
                // from the model. When stdout is used as the failure detail,
                // clear `output` so the dispatcher does not fold a duplicate
                // copy into the model-visible text.
                let used_stdout_as_error =
                    !success && stderr.trim_end().is_empty() && !stdout.trim_end().is_empty();
                ToolResult {
                    success,
                    output: if used_stdout_as_error {
                        ToolOutput::default()
                    } else {
                        stdout.clone().into()
                    },
                    error: if success {
                        if stderr.is_empty() {
                            None
                        } else {
                            Some(stderr)
                        }
                    } else {
                        Some(format_shell_failure_error(status, &stderr, &stdout))
                    },
                }
            }
            Ok(Err(e)) => {
                tokio::join!(abort_drain(stdout_drain), abort_drain(stderr_drain));
                return Err(anyhow::Error::new(e).context("shell_process_wait_failed"));
            }
            Err(_) => {
                observe_shell_cleanup(child.id()).await?;
                // Request group cleanup while the owned child still anchors
                // its identity; settle only after wait confirms it was reaped.
                #[cfg(unix)]
                drop(group_guard);
                child.start_kill()?;
                let termination = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                tokio::join!(abort_drain(stdout_drain), abort_drain(stderr_drain));
                match termination {
                    Ok(Ok(status)) => {
                        if let Some(observer) =
                            zeroclaw_api::session_events::capture::current_tool_observation()
                        {
                            observer.cancel_verified("shell_timeout_process_reaped",serde_json::json!({"source":"host_child_wait","cancellation_scope":"owned_shell_process","exit_status":status.to_string(),"kill_requested":true,"process_reaped":true,"descendant_cleanup":"best_effort_process_group_signal","external_effects_rolled_back":false})).await?;
                        }
                    }
                    _ => anyhow::bail!("shell_termination_unverified_after_timeout"),
                }
                ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!(
                        "Command timed out after {timeout_secs}s and was killed"
                    )),
                }
            }
        };

        // The command ran inside an ephemeral workspace: any files it wrote are
        // invisible on the host and discarded at session end
        // Inject the warning into whichever field the dispatcher surfaces to the
        // model — `output` on success, `error` on failure — so it is never lost.
        if !self.persistent_writes {
            result.output.map_text(with_ephemeral_workspace_warning);
            if let Some(err) = result.error.take() {
                result.error = Some(with_ephemeral_workspace_warning(&err));
            }
        }

        Ok(result)
    }
}

struct DrainHandle {
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
    output: Arc<std::sync::Mutex<DrainOutput>>,
    stop: tokio_util::sync::CancellationToken,
}

#[derive(Clone, Default)]
struct DrainOutput {
    bytes: Vec<u8>,
    truncated: bool,
    complete: bool,
}

fn decode_capture(capture: &DrainOutput) -> String {
    if capture.truncated || !capture.complete {
        decode_truncated_output(&capture.bytes)
    } else {
        decode_output(&capture.bytes)
    }
}

fn spawn_drain<R>(
    reader: Option<R>,
    cap: usize,
    stream: zeroclaw_api::session_events::OutputStream,
    failures: tokio::sync::mpsc::Sender<()>,
) -> DrainHandle
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let output = Arc::new(std::sync::Mutex::new(DrainOutput::default()));
    let shared = Arc::clone(&output);
    let observer = zeroclaw_api::session_events::capture::current_tool_observation();
    let stop = tokio_util::sync::CancellationToken::new();
    let stopping = stop.clone();
    let task = zeroclaw_spawn::spawn!(async move {
        let result = drain_capped_into_observed(
            reader,
            cap,
            shared,
            observer.map(|observer| (observer, stream)),
            stopping,
        )
        .await;
        if result.is_err() {
            let _ = failures.send(()).await;
        }
        result
    });
    DrainHandle { task, output, stop }
}

impl Drop for DrainHandle {
    fn drop(&mut self) {
        // A cancelled tool future must not leave capture workers publishing
        // after the invocation's observation window has been settled.
        self.stop.cancel();
        self.task.abort();
    }
}

async fn finish_drain(mut drain: DrainHandle) -> anyhow::Result<DrainOutput> {
    match tokio::time::timeout(POST_EXIT_DRAIN, &mut drain.task).await {
        Ok(result) => result.map_err(|error| {
            anyhow::Error::msg(format!("shell_output_worker_join_failed: {error}"))
        })??,
        Err(_) => {
            // Capture workers may be committing a durable checkpoint. Wait
            // for their current append to finish; storage failures propagate.
            drain.stop.cancel();
            (&mut drain.task).await.map_err(|error| {
                anyhow::Error::msg(format!("shell_output_worker_join_failed: {error}"))
            })??;
        }
    }
    let output = drain
        .output
        .lock()
        .map_err(|_| anyhow::Error::msg("shell_output_capture_poisoned"))?
        .clone();
    Ok(output)
}

async fn abort_drain(mut drain: DrainHandle) {
    drain.task.abort();
    let _ = (&mut drain.task).await;
}

#[cfg(test)]
async fn drain_capped_into<R>(
    reader: Option<R>,
    cap: usize,
    output: Arc<std::sync::Mutex<DrainOutput>>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    // The historical drain fixture deliberately injects an I/O error; it
    // checks the retained prefix, while production errors propagate.
    let _ = drain_capped_into_observed(
        reader,
        cap,
        output,
        None,
        tokio_util::sync::CancellationToken::new(),
    )
    .await;
}

async fn observe_shell_output(
    observer: &Arc<dyn zeroclaw_api::session_events::capture::ToolObservationPort>,
    stream: zeroclaw_api::session_events::OutputStream,
    offset: usize,
    bytes: &[u8],
) -> anyhow::Result<()> {
    use zeroclaw_api::session_events::*;
    // Preserve exact observed bytes and their original stream offsets.
    let bytes = PayloadRecord::new(PayloadId::new(), "session.bytes/v1".into(), bytes.to_vec())?;
    let observation = PayloadRecord::json(
        "session.tool-observation/v1",
        &ToolObservationPayload {
            operations: vec![ToolObservation::OutputChunk {
                origin: ObservationOrigin::RegisteredTool,
                stream,
                byte_offset: offset as u64,
                bytes_ref: StoredPayloadRef::from(&bytes),
            }],
        },
    )?;
    observer
        .observe(
            EventData::ToolEffectProgressObserved {
                observation_ref: StoredPayloadRef::from(&observation),
            },
            vec![bytes, observation],
        )
        .await?;
    Ok(())
}

async fn observe_shell_cleanup(pid: Option<u32>) -> anyhow::Result<()> {
    use zeroclaw_api::session_events::*;
    if let Some(observer) = zeroclaw_api::session_events::capture::current_tool_observation() {
        let target = PayloadRecord::json("session.evidence/v1", &json!({"process_id":pid}))?;
        let reason = PayloadRecord::json(
            "session.evidence/v1",
            &json!({"reason_key":"shell_timeout","observed":"wait_deadline_elapsed"}),
        )?;
        let observation = PayloadRecord::json(
            "session.tool-observation/v1",
            &ToolObservationPayload {
                operations: vec![ToolObservation::CleanupStarted {
                    origin: ObservationOrigin::RegisteredTool,
                    target_ref: StoredPayloadRef::from(&target),
                    reason_evidence_ref: StoredPayloadRef::from(&reason),
                }],
            },
        )?;
        observer
            .observe(
                EventData::ToolEffectProgressObserved {
                    observation_ref: StoredPayloadRef::from(&observation),
                },
                vec![target, reason, observation],
            )
            .await?;
    }
    Ok(())
}

async fn drain_capped_into_observed<R>(
    reader: Option<R>,
    cap: usize,
    output: Arc<std::sync::Mutex<DrainOutput>>,
    observer: Option<(
        Arc<dyn zeroclaw_api::session_events::capture::ToolObservationPort>,
        zeroclaw_api::session_events::OutputStream,
    )>,
    stop: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let Some(mut reader) = reader else {
        output
            .lock()
            .map_err(|_| anyhow::Error::msg("shell_output_capture_poisoned"))?
            .complete = true;
        return Ok(());
    };
    let mut chunk = [0u8; 8192];
    let mut published = 0;
    loop {
        let stopping = stop.is_cancelled();
        let read = tokio::select! {
            result = reader.read(&mut chunk) => result,
            () = stop.cancelled() => Ok(0),
        };
        let ended = matches!(read, Ok(0) | Err(_));
        let (offset, bytes) = {
            let mut capture = output
                .lock()
                .map_err(|_| anyhow::Error::msg("shell_output_capture_poisoned"))?;
            if let Ok(n) = &read {
                let remaining = cap.saturating_sub(capture.bytes.len());
                let take = (*n).min(remaining);
                capture.bytes.extend_from_slice(&chunk[..take]);
                capture.truncated |= take < *n;
                if *n == 0 && !stopping && !stop.is_cancelled() {
                    capture.complete = true;
                }
            }
            let end = if ended {
                capture.bytes.len()
            } else {
                capture.bytes[published..]
                    .iter()
                    .rposition(|byte| *byte == b'\n')
                    .map_or(published, |index| published + index + 1)
            };
            let offset = published;
            let bytes = if observer.is_some() {
                capture.bytes[published..end].to_vec()
            } else {
                vec![]
            };
            published = end;
            (offset, bytes)
        };
        if let Some((observer, stream)) = &observer
            && !bytes.is_empty()
        {
            observe_shell_output(observer, stream.clone(), offset, &bytes).await?;
        }
        match read {
            Ok(0) => return Ok(()),
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
    }
}

fn exit_status_label(status: std::process::ExitStatus) -> String {
    if let Some(code) = status.code() {
        let code = code.to_string();
        crate::i18n::get_required_cli_string_with_args("tool-shell-exit-status", &[("code", &code)])
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(signal) = status.signal() {
                let signal = signal.to_string();
                return crate::i18n::get_required_cli_string_with_args(
                    "tool-shell-killed-by-signal",
                    &[("signal", &signal)],
                );
            }
        }
        crate::i18n::get_required_cli_string("tool-shell-exited-unsuccessfully")
    }
}

fn format_shell_failure_error(
    status: std::process::ExitStatus,
    stderr: &str,
    stdout: &str,
) -> String {
    let status_text = exit_status_label(status);
    let stderr = stderr.trim_end();
    let detail = if !stderr.is_empty() {
        stderr
    } else {
        stdout.trim_end()
    };
    if detail.is_empty() {
        status_text
    } else {
        crate::i18n::get_required_cli_string_with_args(
            "tool-shell-failure-with-detail",
            &[("status", &status_text), ("detail", detail)],
        )
    }
}

fn append_truncation_marker(output: &mut String, marker: &str) {
    let mut boundary = MAX_OUTPUT_BYTES.min(output.len());
    while boundary > 0 && !output.is_char_boundary(boundary) {
        boundary -= 1;
    }
    output.truncate(boundary);
    output.push_str(marker);
}

/// Compose the child `PATH` for an Android shell: the platform tool dirs
/// (`/system/bin:/system/xbin`) are prefixed onto the curated PATH, with a
/// TUI-provided PATH winning over the daemon's ambient PATH. Yields the bare
/// platform dirs when the resolved base is empty.
fn android_child_path(tui_path: Option<&str>, ambient_path: &str) -> String {
    let base = tui_path.unwrap_or(ambient_path);
    if base.is_empty() {
        "/system/bin:/system/xbin".to_string()
    } else {
        format!("/system/bin:/system/xbin:{base}")
    }
}

/// Doubles for the regressions that hold a command's grammar to the shell
/// that runs it, shared by the shell tool, the shell-backed skill tool and
/// the cron scheduler.
#[cfg(all(any(test, feature = "test-util"), unix))]
#[doc(hidden)]
pub mod shell_grammar_test_support {
    use crate::platform::RuntimeAdapter;
    use crate::security::SecurityPolicy;
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zeroclaw_api::runtime_traits::ShellDialect;

    /// Bash ends `<<$'EOF'` at the `EOF` line and prints the `echo` line as
    /// heredoc body. Any other POSIX shell ends it at the literal `$EOF`
    /// line and runs the `echo`, printing [`RAN_OUTSIDE_BASH`]. The portable
    /// grammar refuses it.
    pub const BASH_ONLY_HEREDOC: &str =
        "cat <<$'EOF'\nheredoc body\n$EOF\necho OUTSIDE_BASH_$((40+2))\nEOF";
    /// Printed only when [`BASH_ONLY_HEREDOC`] runs outside bash.
    pub const RAN_OUTSIDE_BASH: &str = "OUTSIDE_BASH_42";

    /// The host's canonical bash.
    pub fn host_bash() -> Option<PathBuf> {
        zeroclaw_config::platform::resolve_executable(OsStr::new("bash")).ok()
    }

    /// A canonical POSIX shell on this host that is not bash.
    pub fn host_shell_other_than_bash() -> Option<PathBuf> {
        ["/bin/sh", "dash", "zsh", "ksh", "mksh"]
            .into_iter()
            .find_map(|shell| {
                let resolved =
                    zeroclaw_config::platform::resolve_executable(OsStr::new(shell)).ok()?;
                (resolved.file_name() != Some(OsStr::new("bash"))).then_some(resolved)
            })
    }

    /// A wildcard policy with no sandbox, rooted at `workspace`.
    pub fn wildcard_policy(workspace: &Path) -> SecurityPolicy {
        SecurityPolicy {
            autonomy: zeroclaw_config::policy::AutonomyLevel::Full,
            workspace_dir: workspace.to_path_buf(),
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: false,
            sandbox_enabled: Some(false),
            ..SecurityPolicy::default()
        }
    }

    /// A runtime that reports one shell program and builds another, as one
    /// whose shell was resolved earlier, on another `PATH`, can.
    pub struct MispredictingRuntime {
        reported: PathBuf,
        built: PathBuf,
        builds: AtomicUsize,
    }

    impl MispredictingRuntime {
        pub fn new(reported: PathBuf, built: PathBuf) -> Self {
            Self {
                reported,
                built,
                builds: AtomicUsize::new(0),
            }
        }

        pub fn builds(&self) -> usize {
            self.builds.load(Ordering::SeqCst)
        }
    }

    impl RuntimeAdapter for MispredictingRuntime {
        fn name(&self) -> &str {
            "mispredicting"
        }

        fn has_filesystem_access(&self) -> bool {
            true
        }

        fn storage_path(&self) -> PathBuf {
            std::env::temp_dir()
        }

        fn supports_long_running(&self) -> bool {
            true
        }

        fn shell_dialect(&self) -> ShellDialect {
            ShellDialect::Posix
        }

        fn shell_program(&self) -> Option<&OsStr> {
            Some(self.reported.as_os_str())
        }

        fn build_shell_command(
            &self,
            command: &str,
            workspace_dir: &Path,
        ) -> anyhow::Result<tokio::process::Command> {
            self.builds.fetch_add(1, Ordering::SeqCst);
            let mut process = tokio::process::Command::new(&self.built);
            process.arg("-c").arg(command).current_dir(workspace_dir);
            Ok(process)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct OutputObserver {
        observed: std::sync::Mutex<
            Vec<(
                zeroclaw_api::session_events::EventData,
                Vec<zeroclaw_api::session_events::PayloadRecord>,
            )>,
        >,
        fail: bool,
    }
    #[async_trait]
    impl zeroclaw_api::session_events::capture::ToolObservationPort for OutputObserver {
        fn started_event_id(&self) -> zeroclaw_api::session_events::EventId {
            zeroclaw_api::session_events::EventId::from("fixture-start")
        }
        async fn observe(
            &self,
            data: zeroclaw_api::session_events::EventData,
            payloads: Vec<zeroclaw_api::session_events::PayloadRecord>,
        ) -> anyhow::Result<zeroclaw_api::session_events::AppendReceipt> {
            use zeroclaw_api::session_events::*;
            if self.fail {
                anyhow::bail!("fixture_store_unavailable");
            }
            self.observed
                .lock()
                .expect("observations")
                .push((data, payloads));
            let stream = SessionStreamId::from("fixture-stream");
            Ok(AppendReceipt {
                first: EventCursor {
                    stream_id: stream,
                    sequence: 1,
                },
                last: EventCursor {
                    stream_id: stream,
                    sequence: 1,
                },
                event_ids: vec![EventId::new()],
            })
        }
    }
    struct SplitOutput(std::collections::VecDeque<Vec<u8>>);
    impl tokio::io::AsyncRead for SplitOutput {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some(bytes) = self.0.pop_front() {
                buf.put_slice(&bytes);
            }
            Poll::Ready(Ok(()))
        }
    }
    #[tokio::test]
    async fn shell_output_observer_preserves_offsets_binary_and_split_credentials() {
        use zeroclaw_api::session_events::*;
        let observer = Arc::new(OutputObserver {
            observed: Default::default(),
            fail: false,
        });
        let output = Arc::new(std::sync::Mutex::new(DrainOutput::default()));
        let first = b"token=fixture_secret_value\n";
        let binary = vec![0xff, 0, 0xc3, 0x28, b'\n'];
        let source = SplitOutput(std::collections::VecDeque::from([
            b"token=fixture_".to_vec(),
            b"secret_value\n".to_vec(),
            binary.clone(),
        ]));
        drain_capped_into_observed(
            Some(source),
            1024,
            output.clone(),
            Some((observer.clone(), OutputStream::Stdout)),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("drain");
        let observations = observer.observed.lock().expect("observations");
        assert_eq!(observations.len(), 2);
        let mut captured = vec![];
        for (index, (data, payloads)) in observations.iter().enumerate() {
            let EventData::ToolEffectProgressObserved { observation_ref } = data else {
                panic!("progress");
            };
            let record = payloads
                .iter()
                .find(|payload| payload.payload_id == observation_ref.payload_id)
                .expect("observation payload");
            let decoded: ToolObservationPayload =
                serde_json::from_slice(&record.body).expect("codec");
            let ToolObservation::OutputChunk {
                byte_offset,
                bytes_ref,
                ..
            } = &decoded.operations[0]
            else {
                panic!("output");
            };
            assert_eq!(
                *byte_offset,
                if index == 0 { 0 } else { first.len() as u64 }
            );
            let bytes = &payloads
                .iter()
                .find(|payload| payload.payload_id == bytes_ref.payload_id)
                .expect("bytes")
                .body;
            if index == 1 {
                assert_eq!(bytes, &binary);
            }
            captured.extend_from_slice(bytes);
        }
        let mut original = first.to_vec();
        original.extend_from_slice(&binary);
        assert_eq!(captured, original);
        assert_eq!(output.lock().expect("output").bytes, original);
    }
    #[tokio::test]
    async fn shell_output_storage_failure_propagates() {
        use zeroclaw_api::session_events::OutputStream;
        let observer = Arc::new(OutputObserver {
            observed: Default::default(),
            fail: true,
        });
        assert!(
            drain_capped_into_observed(
                Some(&b"fixture\n"[..]),
                1024,
                Arc::new(std::sync::Mutex::new(DrainOutput::default())),
                Some((observer, OutputStream::Stderr)),
                tokio_util::sync::CancellationToken::new()
            )
            .await
            .is_err()
        );
    }

    struct ErrorAfterBytes {
        bytes: Option<Vec<u8>>,
    }

    impl tokio::io::AsyncRead for ErrorAfterBytes {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some(bytes) = self.bytes.take() {
                buf.put_slice(&bytes);
                Poll::Ready(Ok(()))
            } else {
                Poll::Ready(Err(std::io::Error::other("injected read failure")))
            }
        }
    }

    #[tokio::test]
    async fn incomplete_drain_preserves_utf8_prefix_below_capture_limit() {
        let mut bytes = "€".repeat(12).into_bytes();
        bytes.push(0xe2);
        let output = Arc::new(std::sync::Mutex::new(DrainOutput::default()));

        drain_capped_into(
            Some(ErrorAfterBytes { bytes: Some(bytes) }),
            MAX_OUTPUT_BYTES,
            Arc::clone(&output),
        )
        .await;

        let capture = output.lock().unwrap().clone();
        assert!(!capture.complete);
        assert!(!capture.truncated);
        let decoded = decode_capture(&capture);
        assert!(
            decoded.starts_with(&"€".repeat(12)),
            "decoded text: {decoded:?}"
        );
        assert!(decoded.ends_with('\u{fffd}'), "decoded text: {decoded:?}");
    }

    #[test]
    fn android_child_path_prefixes_platform_dirs_with_tui_path_winning() {
        assert_eq!(
            super::android_child_path(Some("/usr/local/bin"), "/daemon"),
            "/system/bin:/system/xbin:/usr/local/bin"
        );
        assert_eq!(
            super::android_child_path(None, "/daemon"),
            "/system/bin:/system/xbin:/daemon"
        );
        assert_eq!(
            super::android_child_path(None, ""),
            "/system/bin:/system/xbin"
        );
    }

    #[test]
    fn is_android_returns_bool_without_panicking() {
        let _ = zeroclaw_api::platform::is_android();
    }
    use super::*;
    use crate::platform::{DockerRuntime, NativeRuntime, RuntimeAdapter};
    use crate::security::{AutonomyLevel, SecurityPolicy};
    use zeroclaw_config::schema::DockerRuntimeConfig;
    use zeroclaw_tools::wrappers::RateLimitedTool;

    #[tokio::test]
    async fn get_session_id_returns_scoped_session_id() {
        let got = crate::agent::loop_::scope_session_id(Some("gw_abc-123".to_string()), async {
            get_session_id()
        })
        .await;
        assert_eq!(got, Some("gw_abc-123".to_string()));
    }

    #[test]
    fn get_session_id_none_outside_a_scoped_turn() {
        assert_eq!(get_session_id(), None);
    }

    #[tokio::test]
    async fn get_session_id_none_for_empty_session_id() {
        let got =
            crate::agent::loop_::scope_session_id(Some(String::new()), async { get_session_id() })
                .await;
        assert_eq!(got, None);
    }

    fn test_security(autonomy: AutonomyLevel) -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy,
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        })
    }

    fn test_security_with_allowed_commands(
        autonomy: AutonomyLevel,
        commands: &[&str],
    ) -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy,
            workspace_dir: std::env::temp_dir(),
            allowed_commands: commands
                .iter()
                .map(|command| (*command).to_string())
                .collect(),
            ..SecurityPolicy::default()
        })
    }

    #[cfg(unix)]
    fn unrestricted_shell_test_security() -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: false,
            ..SecurityPolicy::default()
        })
    }

    fn unrestricted_shell_policy() -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: false,
            ..SecurityPolicy::default()
        })
    }

    fn test_runtime() -> Arc<dyn RuntimeAdapter> {
        #[cfg(windows)]
        let runtime = NativeRuntime::with_shell("cmd.exe".into());
        #[cfg(not(windows))]
        let runtime = NativeRuntime::new();
        Arc::new(runtime)
    }

    #[cfg(windows)]
    fn stdin_reader_command() -> &'static str {
        "more"
    }

    #[cfg(not(windows))]
    fn stdin_reader_command() -> &'static str {
        "cat"
    }

    #[cfg(windows)]
    fn success_with_stderr_command() -> &'static str {
        "echo out && echo warn 1>&2"
    }

    #[cfg(not(windows))]
    fn success_with_stderr_command() -> &'static str {
        "echo out; echo warn >&2"
    }

    #[cfg(windows)]
    fn failure_with_stderr_command() -> &'static str {
        "echo fail_msg 1>&2 && exit 2"
    }

    #[cfg(not(windows))]
    fn failure_with_stderr_command() -> &'static str {
        "echo fail_msg >&2; exit 2"
    }

    #[cfg(windows)]
    fn failure_stdout_only_command() -> &'static str {
        "echo fail_out && exit 3"
    }

    #[cfg(not(windows))]
    fn failure_stdout_only_command() -> &'static str {
        "echo fail_out; exit 3"
    }

    #[cfg(windows)]
    fn failure_silent_command() -> &'static str {
        "exit 4"
    }

    #[cfg(not(windows))]
    fn failure_silent_command() -> &'static str {
        "exit 4"
    }

    #[cfg(windows)]
    fn medium_risk_write_command() -> &'static str {
        "copy NUL zeroclaw_shell_approval_test"
    }

    #[cfg(not(windows))]
    fn medium_risk_write_command() -> &'static str {
        "touch zeroclaw_shell_approval_test"
    }

    fn medium_risk_write_base() -> &'static str {
        medium_risk_write_command()
            .split_whitespace()
            .next()
            .expect("medium-risk test command should have a base command")
    }

    /// The shell tool as assembled in production: `RateLimitedTool<ShellTool>`.
    /// ShellTool owns its own dialect-aware command + forbidden-path validation,
    /// so (like `SkillShellTool`) it is not wrapped in the generic POSIX
    /// `PathGuardedTool`. Tests exercise this exact shape.
    fn wrapped_shell(security: Arc<SecurityPolicy>) -> RateLimitedTool<ShellTool> {
        RateLimitedTool::new(ShellTool::new(security.clone(), test_runtime()), security)
    }

    /// A forbidden path argument is refused by whichever guard sees it first,
    /// and the two guards word it differently. On a Windows shell dialect the
    /// policy's own scan inside `validate_command_execution_for_shell` runs
    /// before the tool body and reports `Command blocked: forbidden path
    /// argument`; on POSIX dialects that scan is skipped (an operator may
    /// legitimately allow absolute arguments there) and the refusal comes from
    /// the shell tool's workspace scan as `Path blocked by security policy`.
    /// Both are the same verdict, so assert the refusal rather than one
    /// platform's phrasing.
    fn assert_path_argument_blocked(result: &ToolResult, context: &str) {
        assert!(
            !result.success,
            "{context}: the forbidden path argument must be refused, got: {result:?}"
        );
        let error = result.error.as_deref().unwrap_or("");
        assert!(
            error.contains("Path blocked") || error.contains("forbidden path argument"),
            "{context}: expected a path-guard refusal, got: {error:?}"
        );
    }

    #[test]
    fn shell_tool_name() {
        let tool = ShellTool::new(test_security(AutonomyLevel::Supervised), test_runtime());
        assert_eq!(tool.name(), "shell");
    }

    #[test]
    fn shell_tool_description() {
        let tool = ShellTool::new(test_security(AutonomyLevel::Supervised), test_runtime());
        assert!(!tool.description().is_empty());
    }

    #[test]
    fn shell_tool_schema_has_command() {
        let tool = ShellTool::new(test_security(AutonomyLevel::Supervised), test_runtime());
        let schema = tool.parameters_schema();
        assert!(schema["properties"]["command"].is_object());
        assert!(
            schema["required"]
                .as_array()
                .expect("schema required field should be an array")
                .contains(&json!("command"))
        );
        assert!(
            schema["properties"].get("approved").is_none(),
            "approved must not be model-facing; runtime injects it after the approval gate (#12227)"
        );
    }

    #[cfg(all(any(unix, windows), not(target_os = "android")))]
    #[tokio::test]
    async fn rebuilt_shell_tool_adopts_reloaded_runtime_shell_dialect() {
        use crate::platform::{ShellDialect, create_runtime};
        use zeroclaw_config::schema::Config;

        let mut config = Config::default();
        #[cfg(target_os = "windows")]
        {
            config.runtime.shell = Some("cmd".into());
        }
        #[cfg(not(target_os = "windows"))]
        {
            config.runtime.shell = Some("sh".into());
        }

        let security = Arc::new(SecurityPolicy {
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        });
        let build_shell_tool = |config: &Config| {
            let runtime: Arc<dyn RuntimeAdapter> =
                Arc::from(create_runtime(&config.runtime).expect("runtime should rebuild"));
            ShellTool::new(security.clone(), runtime)
        };

        let before_reload = build_shell_tool(&config);
        #[cfg(target_os = "windows")]
        assert_eq!(
            before_reload.runtime.shell_dialect(),
            ShellDialect::WindowsCmd
        );
        #[cfg(not(target_os = "windows"))]
        assert_eq!(before_reload.runtime.shell_dialect(), ShellDialect::Posix);
        let before_result = before_reload
            .execute(json!({"command": "echo Env:NAME"}))
            .await
            .expect("pre-reload shell should return a tool result");
        assert!(
            before_result.success,
            "the pre-reload non-PowerShell policy should accept the probe: {before_result:?}"
        );

        // A daemon reload re-reads Config and rebuilds the subsystem graph.
        // Use an executable shim named `pwsh` on Unix so the real runtime
        // factory validates the reloaded value without requiring PowerShell to
        // be installed; policy rejection occurs before the shim can spawn.
        #[cfg(unix)]
        let powershell_dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            let powershell = powershell_dir.path().join("pwsh");
            // Keep the failing shim bytes outside this process's writes so a
            // concurrent fork cannot make a later exec fail with ETXTBSY.
            let fixture =
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/exit-99.sh");
            std::os::unix::fs::symlink(&fixture, &powershell)
                .expect("symlink PowerShell stand-in fixture");
            config.runtime.shell = Some(powershell.to_string_lossy().into_owned());
        }
        #[cfg(target_os = "windows")]
        {
            config.runtime.shell = Some("powershell".into());
        }

        let after_reload = build_shell_tool(&config);
        assert_eq!(
            after_reload.runtime.shell_dialect(),
            ShellDialect::PowerShell
        );
        let after_result = after_reload
            .execute(json!({"command": "echo Env:NAME", "approved": true}))
            .await
            .expect("reloaded shell should return a policy result");
        assert!(!after_result.success);
        assert!(
            after_result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("not allowed")),
            "the rebuilt PowerShell path must apply provider-aware validation: {after_result:?}"
        );
    }

    #[tokio::test]
    async fn shell_stdin_is_eof_not_the_terminal() {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: std::env::temp_dir(),
            allowed_commands: vec![stdin_reader_command().into()],
            ..SecurityPolicy::default()
        });
        let tool = ShellTool::new(security, test_runtime());
        let fut = tool.execute(json!({"command": stdin_reader_command()}));
        let res = tokio::time::timeout(std::time::Duration::from_secs(10), fut).await;
        assert!(
            res.is_ok(),
            "a stdin-reading command hung — stdin is not null and may reach the terminal"
        );
        assert!(
            res.unwrap()
                .expect("stdin reader should return a result")
                .success
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_child_cannot_open_owners_controlling_terminal() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        const CHILD_MODE: &str = "ZEROCLAW_TEST_SHELL_TERMINAL_CHILD";
        const TEST_NAME: &str =
            "tools::shell::tests::shell_child_cannot_open_owners_controlling_terminal";

        if std::env::var_os(CHILD_MODE).is_none() {
            let mut master_fd = -1;
            let mut slave_fd = -1;
            // SAFETY: the output pointers are valid, and optional settings are null.
            let result = unsafe {
                libc::openpty(
                    &mut master_fd,
                    &mut slave_fd,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(result, 0, "openpty: {}", std::io::Error::last_os_error());
            // SAFETY: openpty supplied two distinct, owned descriptors.
            let (master, slave) = unsafe {
                (
                    OwnedFd::from_raw_fd(master_fd),
                    OwnedFd::from_raw_fd(slave_fd),
                )
            };
            for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
                // SAFETY: both descriptors remain live throughout this setup.
                assert_ne!(
                    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                    -1
                );
            }

            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", TEST_NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD_MODE, "1")
                .stdin(Stdio::from(slave))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            // SAFETY: only libc syscalls and errno conversion run between fork and exec.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1
                        || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1
                        || libc::tcsetpgrp(libc::STDIN_FILENO, libc::getpgrp()) == -1
                    {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
            let mut command = tokio::process::Command::from(command);
            command.kill_on_drop(true);
            let output = tokio::time::timeout(Duration::from_secs(10), command.output())
                .await
                .expect("isolated PTY test should finish")
                .expect("isolated PTY test should spawn");
            assert!(
                output.status.success(),
                "isolated PTY test failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let tty = std::fs::File::open("/dev/tty").expect("test owner must have a terminal");
        // SAFETY: tty is live; the process-group query takes no pointers.
        let owner_group = unsafe { libc::getpgrp() };
        assert_eq!(unsafe { libc::tcgetpgrp(tty.as_raw_fd()) }, owner_group);
        // Admit the probe so policy rejection cannot masquerade as terminal isolation.
        let security = Arc::new(SecurityPolicy {
            allowed_roots_read_only: vec!["/dev/tty".into()],
            ..(*unrestricted_shell_test_security()).clone()
        });
        let tool = ShellTool::new(security, test_runtime()).with_timeout_secs(2);
        let result = tool
            .execute(json!({
                "command": "if ( : < /dev/tty ) 2> /dev/null; then printf attached; else printf detached; fi"
            }))
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);
        assert_eq!(result.output.trim(), "detached");
        // SAFETY: tty still refers to this subprocess's isolated terminal.
        assert_eq!(unsafe { libc::tcgetpgrp(tty.as_raw_fd()) }, owner_group);
    }

    #[tokio::test]
    async fn shell_executes_allowed_command() {
        let tool = ShellTool::new(test_security(AutonomyLevel::Supervised), test_runtime());
        let result = tool
            .execute(json!({"command": "echo hello"}))
            .await
            .expect("echo command execution should succeed");
        assert!(result.success);
        assert!(result.output.trim().contains("hello"));
        assert!(result.error.is_none());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn powershell_bounded_command_configures_redirected_stdout_as_utf8() {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: false,
            ..SecurityPolicy::default()
        });
        let runtime: Arc<dyn RuntimeAdapter> =
            Arc::new(NativeRuntime::with_shell("powershell".into()));
        let tool = ShellTool::new(security, runtime);

        let encoding = tool
            .execute(json!({
                "command": "Write-Output $OutputEncoding.WebName",
                "approved": true
            }))
            .await
            .expect("PowerShell encoding probe should return a result");
        assert!(encoding.success, "PowerShell command failed: {encoding:?}");
        assert_eq!(encoding.output.trim(), "utf-8");

        let output = tool
            .execute(json!({
                "command": "Write-Output '标准输出'",
                "approved": true
            }))
            .await
            .expect("PowerShell UTF-8 output should return a result");
        assert!(output.success, "PowerShell command failed: {output:?}");
        assert_eq!(output.output.trim(), "标准输出");
        assert!(output.error.is_none());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn powershell_hidden_redirected_output_decodes_stdout_and_stderr_as_utf8() {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: false,
            ..SecurityPolicy::default()
        });
        let runtime: Arc<dyn RuntimeAdapter> =
            Arc::new(NativeRuntime::with_shell("powershell".into()));
        let tool = ShellTool::new(security, runtime);
        // This full-script fixture is intentionally outside the bounded grammar.
        // Emit UTF-8 bytes explicitly so this test isolates hidden redirected capture/decoding.
        let command = "$stdout = [Text.Encoding]::UTF8.GetBytes('标准输出'); [Console]::OpenStandardOutput().Write($stdout, 0, $stdout.Length); $stderr = [Text.Encoding]::UTF8.GetBytes('标准错误'); [Console]::OpenStandardError().Write($stderr, 0, $stderr.Length)";

        let result = tool
            .execute(json!({"command": command, "approved": true}))
            .await
            .expect("PowerShell execution should return a result");

        assert!(result.success, "PowerShell command failed: {result:?}");
        assert_eq!(result.output, "标准输出");
        assert_eq!(result.error.as_deref(), Some("标准错误"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shell_executes_windows_nul_redirect_through_cmd_exe() {
        // Native-Windows runtime boundary through the FULLY WRAPPED production
        // shape (`RateLimitedTool<ShellTool>`). `test_runtime()` is
        // `NativeRuntime`, which reports `WindowsCmd`, so ShellTool's own
        // dialect-aware validation accepts a redirect to the `nul` null device
        // and cmd.exe then resolves `nul` to the discard-only device. Because the
        // shell tool now owns its forbidden-path scan (no outer POSIX
        // `PathGuardedTool`), the `\\.\nul` device form is no longer rejected
        // ahead of the tool. Proves the allow decision AND real execution.
        let tool = wrapped_shell(test_security(AutonomyLevel::Supervised));

        // Bare `2>nul`: stderr is discarded, stdout is preserved, command succeeds.
        let result = tool
            .execute(json!({"command": "echo zeroclaw_nul_stdout 2>nul"}))
            .await
            .expect("`2>nul` command should return a result");
        assert!(
            result.success,
            "`2>nul` must be allowed and execute on Windows: {:?}",
            result.error
        );
        assert!(result.output.trim().contains("zeroclaw_nul_stdout"));
        assert!(result.error.is_none());

        // Full `\\.\nul` device form redirecting stdout: nothing is written to a
        // real workspace file, and the command still succeeds.
        let result = tool
            .execute(json!({"command": r"echo zeroclaw_dev >\\.\nul"}))
            .await
            .expect(r"`>\\.\nul` command should return a result");
        assert!(
            result.success,
            r"`>\\.\nul` must be allowed and execute on Windows: {:?}",
            result.error
        );
        assert!(result.error.is_none());
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn shell_rejects_nul_redirect_through_posix_production_shape() {
        // The POSIX counterpart, through the same production shape. On a POSIX
        // sink (Unix native, Docker `sh -c`, cron `sh -c`) `nul` is an ordinary
        // relative filename, so a redirect to it — bare `nul` or the `\\.\nul`
        // device form — must stay blocked as an unsafe file redirect. This is the
        // boundary the fix protects: dropping the outer `PathGuardedTool` must not
        // weaken POSIX rejection, because ShellTool's own dialect-aware scan runs.
        let tool = wrapped_shell(test_security(AutonomyLevel::Supervised));
        for cmd in ["echo zeroclaw x >nul", r"echo zeroclaw x >\\.\nul"] {
            let result = tool
                .execute(json!({ "command": cmd }))
                .await
                .expect("command should return a result");
            assert!(
                !result.success,
                "POSIX must reject a redirect to `nul` as an unsafe file target: {cmd}"
            );
        }
    }

    /// Reported regression: with the default forbidden `/dev`, the workspace
    /// path scan glued the closing `)` or backtick of a substitution onto a
    /// `2>/dev/null` redirect and refused `/dev/null)`. The commands must run,
    /// and a forbidden path inside a substitution must still be refused under
    /// its own name.
    #[cfg(unix)]
    #[tokio::test]
    async fn shell_allows_null_redirects_inside_posix_substitutions() {
        let tool = wrapped_shell(unrestricted_shell_test_security());
        for (cmd, expected) in [
            ("x=$(echo zc-subst 2>/dev/null); echo \"$x\"", "zc-subst"),
            ("(echo zc-group 2>/dev/null)", "zc-group"),
            ("echo \"`echo zc-tick 2>/dev/null`\"", "zc-tick"),
        ] {
            let result = tool
                .execute(json!({ "command": cmd }))
                .await
                .expect("command should return a result");
            assert!(result.success, "{cmd} must run, got: {result:?}");
            assert!(result.output.contains(expected), "{cmd}: {result:?}");
        }

        let result = tool
            .execute(json!({ "command": "x=$(cat /etc/passwd 2>/dev/null)" }))
            .await
            .expect("command should return a result");
        assert_path_argument_blocked(&result, "forbidden path inside $(...)");
        let error = result.error.as_deref().unwrap_or("");
        assert!(
            error.ends_with("/etc/passwd"),
            "the blocked path must not carry the closing `)`: {error:?}"
        );
    }

    #[tokio::test]
    async fn shell_reports_invalid_docker_workspace_root() {
        let workspace = tempfile::tempdir().expect("workspace tempdir should be created");
        let missing_root = workspace.path().join("missing-root");
        let missing_root_text = missing_root.to_string_lossy().into_owned();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: false,
            ..SecurityPolicy::default()
        });
        let runtime = Arc::new(DockerRuntime::new(DockerRuntimeConfig {
            allowed_workspace_roots: vec![missing_root_text.clone()],
            ..DockerRuntimeConfig::default()
        }));
        let tool = ShellTool::new(security, runtime);

        let result = tool
            .execute(json!({"command": "echo hello"}))
            .await
            .expect("invalid Docker root should return a tool result");

        assert!(!result.success);
        let error = result.error.as_deref().unwrap_or("");
        assert!(error.contains("Failed to canonicalize Docker workspace root"));
        assert!(error.contains(missing_root_text.as_str()));
    }

    #[tokio::test]
    async fn shell_blocks_disallowed_command() {
        let tool = ShellTool::new(test_security(AutonomyLevel::Supervised), test_runtime());
        let result = tool
            .execute(json!({"command": "zeroclaw_disallowed_test_command"}))
            .await
            .expect("disallowed command execution should return a result");
        assert!(!result.success);
        let error = result.error.as_deref().unwrap_or("");
        assert!(error.contains("not allowed"), "unexpected error: {error}");
    }

    #[tokio::test]
    async fn shell_policy_blocks_powershell_native_high_risk_command() {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: true,
            ..SecurityPolicy::default()
        });
        let runtime: Arc<dyn RuntimeAdapter> = Arc::new(NativeRuntime::with_shell("pwsh".into()));
        let tool = ShellTool::new(security, runtime);

        let result = tool
            .execute(json!({"command": "Remove-Item important.txt"}))
            .await
            .expect("policy rejection should be returned as a tool result");

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("high-risk")),
            "PowerShell-native operation must be blocked before spawn: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn wrapped_shell_blocks_windows_relative_path_for_powershell() {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            allowed_commands: vec!["cat".into()],
            ..SecurityPolicy::default()
        });
        let runtime: Arc<dyn RuntimeAdapter> = Arc::new(NativeRuntime::with_shell("pwsh".into()));
        let tool = RateLimitedTool::new(ShellTool::new(security.clone(), runtime), security);

        let result = tool
            .execute(json!({"command": "cat ..\\secret.txt"}))
            .await
            .expect("path rejection should be returned as a tool result");

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("forbidden path argument")),
            "Windows-relative path must be blocked before spawn: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn wrapped_shell_blocks_powershell_stop_parsing_native_mutation() {
        // `git --% push` would reach native Git as `push` on PowerShell while
        // policy sees only `--%` as the first argument. The dialect-aware
        // validator must reject it before the process is ever built, so the
        // guard holds on this Unix host too.
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            allowed_commands: vec!["git".into()],
            block_high_risk_commands: true,
            ..SecurityPolicy::default()
        });
        let runtime: Arc<dyn RuntimeAdapter> = Arc::new(NativeRuntime::with_shell("pwsh".into()));
        let tool = RateLimitedTool::new(ShellTool::new(security.clone(), runtime), security);

        let result = tool
            .execute(json!({"command": "git --% push origin main"}))
            .await
            .expect("policy rejection should be returned as a tool result");

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("not allowed by security policy")),
            "stop-parsing native mutation must be blocked before spawn: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn wrapped_shell_blocks_powershell_mixed_quoted_provider_path() {
        // `cat E'nv:'PATH` binds as the `Env:PATH` provider read on PowerShell,
        // but the interior quote hides the `Env:` prefix from policy's raw-token
        // provider check. The bounded grammar rejects the mixed quoted/unquoted
        // token so it is blocked before the process is ever built.
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            allowed_commands: vec!["cat".into()],
            block_high_risk_commands: true,
            ..SecurityPolicy::default()
        });
        let runtime: Arc<dyn RuntimeAdapter> = Arc::new(NativeRuntime::with_shell("pwsh".into()));
        let tool = RateLimitedTool::new(ShellTool::new(security.clone(), runtime), security);

        let result = tool
            .execute(json!({"command": "cat E'nv:'PATH"}))
            .await
            .expect("policy rejection should be returned as a tool result");

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("not allowed by security policy")),
            "mixed-quoted provider path must be blocked before spawn: {:?}",
            result.error
        );
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn powershell_agent_shell_executes_safe_pipeline_and_rejects_dangerous_alias() {
        let workspace = tempfile::TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: true,
            ..SecurityPolicy::default()
        });
        let runtime: Arc<dyn RuntimeAdapter> =
            Arc::new(NativeRuntime::with_shell("powershell".into()));
        let tool = ShellTool::new(security, runtime);

        let safe = tool
            .execute(json!({
                    "command": "Write-Output \"quoted safe value\" | Select-Object -First 1"
            }))
            .await
            .expect("safe PowerShell pipeline should return a tool result");
        assert!(safe.success, "{:?}", safe.error);
        assert!(safe.output.contains("quoted safe value"), "{}", safe.output);

        let dangerous = tool
            .execute(json!({"command": "ac .\\blocked.txt value", "approved": true}))
            .await
            .expect("dangerous PowerShell alias should return a policy result");
        assert!(!dangerous.success);
        assert!(
            dangerous
                .error
                .as_deref()
                .is_some_and(|error| error.contains("high-risk")),
            "{:?}",
            dangerous.error
        );
        assert!(!workspace.path().join("blocked.txt").exists());
    }

    #[tokio::test]
    async fn shell_uses_runtime_dialect_to_reject_powershell_expression_bypass() {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: std::env::temp_dir(),
            allowed_commands: vec!["echo".into()],
            ..SecurityPolicy::default()
        });
        // Policy rejection happens before spawn, so this test does not require
        // pwsh to be installed on the host.
        let runtime: Arc<dyn RuntimeAdapter> = Arc::new(NativeRuntime::with_shell("pwsh".into()));
        let tool = ShellTool::new(security, runtime);

        let result = tool
            .execute(json!({
                "command": "echo ([System.IO.File]::Delete('important.txt'))"
            }))
            .await
            .expect("policy rejection should be returned as a tool result");

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("not allowed")),
            "PowerShell expression must be rejected before spawn: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn shell_blocks_readonly() {
        let tool = ShellTool::new(test_security(AutonomyLevel::ReadOnly), test_runtime());
        let result = tool
            .execute(json!({"command": "ls"}))
            .await
            .expect("readonly command execution should return a result");
        assert!(!result.success);
        assert!(
            result
                .error
                .as_ref()
                .expect("error field should be present for blocked command")
                .contains("not allowed")
        );
    }

    #[tokio::test]
    async fn shell_missing_command_param() {
        let tool = ShellTool::new(test_security(AutonomyLevel::Supervised), test_runtime());
        let result = tool.execute(json!({})).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("command"));
    }

    #[tokio::test]
    async fn shell_wrong_type_param() {
        let tool = ShellTool::new(test_security(AutonomyLevel::Supervised), test_runtime());
        let result = tool.execute(json!({"command": 123})).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn shell_captures_exit_code_and_stderr_on_failure() {
        let tool = ShellTool::new(unrestricted_shell_policy(), test_runtime());
        let result = tool
            .execute(json!({"command": failure_with_stderr_command()}))
            .await
            .expect("failing command should return a result");
        assert!(!result.success);
        let error = result.error.as_deref().unwrap_or("");
        let status = expected_exit_status_label(2);
        assert!(
            error.contains(&status) && error.contains("fail_msg"),
            "failed shell result must surface the exit status and stderr, got: {error:?}"
        );
    }

    #[tokio::test]
    async fn shell_uses_stdout_in_error_when_stderr_is_empty_on_failure() {
        let tool = ShellTool::new(unrestricted_shell_policy(), test_runtime());
        let result = tool
            .execute(json!({"command": failure_stdout_only_command()}))
            .await
            .expect("failing command should return a result");
        assert!(!result.success);
        let error = result.error.as_deref().unwrap_or("");
        let status = expected_exit_status_label(3);
        assert!(
            error.contains(&status) && error.contains("fail_out"),
            "failed shell result must fall back to stdout when stderr is empty, got: {error:?}"
        );
        assert!(
            result.output.is_empty(),
            "stdout already included in error must not also remain in output (dispatcher would duplicate it), got: {}",
            result.output
        );
    }

    #[tokio::test]
    async fn shell_reports_exit_status_when_failure_has_no_output() {
        let tool = ShellTool::new(unrestricted_shell_policy(), test_runtime());
        let result = tool
            .execute(json!({"command": failure_silent_command()}))
            .await
            .expect("failing command should return a result");
        assert!(!result.success);
        assert_eq!(
            result.error.as_deref(),
            Some(expected_exit_status_label(4).as_str())
        );
    }

    /// Builds the expected status label through the same Fluent helper as the
    /// tool, so these tests pass under any configured locale.
    fn expected_exit_status_label(code: i32) -> String {
        let code = code.to_string();
        crate::i18n::get_required_cli_string_with_args("tool-shell-exit-status", &[("code", &code)])
    }

    // ── Ephemeral-workspace warning────────────────

    #[tokio::test]
    async fn shell_warns_on_ephemeral_workspace() {
        let tool = ShellTool::new(test_security(AutonomyLevel::Supervised), test_runtime())
            .with_persistent_writes(false);
        let result = tool
            .execute(json!({"command": "echo hello"}))
            .await
            .expect("echo command should run");
        assert!(result.success);
        assert!(
            result.output.contains("EPHEMERAL WORKSPACE"),
            "ephemeral warning must be present in output, got: {}",
            result.output
        );
        assert!(
            result.output.contains("mount_workspace"),
            "warning must name the config key to fix it, got: {}",
            result.output
        );
        assert!(
            result.output.contains("hello"),
            "original command output must be preserved, got: {}",
            result.output
        );
    }

    #[tokio::test]
    async fn shell_warns_on_ephemeral_workspace_failure_path() {
        let tool = ShellTool::new(test_security(AutonomyLevel::Supervised), test_runtime())
            .with_persistent_writes(false);
        // Use a bare (non-path-looking) name so the command fails on a missing
        // directory rather than being stopped by the shell tool's own forbidden-
        // path guard. An absolute `/nonexistent...` would be rejected before it
        // ever runs, and this test is about the ephemeral banner on a *runtime*
        // failure, not about path gating.
        let result = tool
            .execute(json!({"command": "ls nonexistent_dir_xyz_4627"}))
            .await
            .expect("command should return a result");
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("EPHEMERAL WORKSPACE"),
            "ephemeral warning must reach the error field on failures, got: {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn shell_warns_on_ephemeral_success_with_stderr() {
        let tool = ShellTool::new(test_security(AutonomyLevel::Full), test_runtime())
            .with_persistent_writes(false);
        let result = tool
            .execute(json!({"command": success_with_stderr_command()}))
            .await
            .expect("command should run");
        assert!(
            result.success,
            "command should exit 0, got error: {:?}",
            result.error
        );
        assert!(
            result.output.contains("EPHEMERAL WORKSPACE") && result.output.contains("out"),
            "output must carry banner and preserve stdout, got: {}",
            result.output
        );
        let err = result.error.as_deref().unwrap_or("");
        assert!(
            err.contains("EPHEMERAL WORKSPACE") && err.contains("warn"),
            "error must carry banner and preserve stderr, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn shell_no_warning_when_persistent() {
        let tool = ShellTool::new(test_security(AutonomyLevel::Supervised), test_runtime());
        let result = tool
            .execute(json!({"command": "echo hello"}))
            .await
            .expect("echo command should run");
        assert!(result.success);
        assert!(
            !result.output.contains("EPHEMERAL WORKSPACE"),
            "no ephemeral warning expected on a persistent runtime, got: {}",
            result.output
        );
    }

    #[tokio::test]
    async fn shell_blocks_absolute_path_argument() {
        let tool = wrapped_shell(test_security_with_allowed_commands(
            AutonomyLevel::Supervised,
            &["cat"],
        ));
        let result = tool
            .execute(json!({"command": format!("cat {}", absolute_path_outside_workspace())}))
            .await
            .expect("absolute path argument should be blocked");
        assert_path_argument_blocked(&result, "absolute path argument");
    }

    /// End-to-end regression for a traversal behind `://`: with a directory
    /// named `x:` in the workspace, `x://../../outside/o.txt` is an ordinary
    /// relative path. Driving the real wrapped shell tool, the read and the
    /// write are both refused before the command runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn shell_blocks_traversal_in_url_like_argument_end_to_end() {
        let root = std::env::temp_dir().join(format!(
            "zeroclaw_shell_e2e_url_like_traversal_{}",
            uuid::Uuid::new_v4()
        ));
        let workspace = root.join("workspace");
        let outside = root.join("outside");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(workspace.join("x:")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("o.txt"), "outside-content\n").unwrap();

        // The default profile: supervised, confined to the workspace.
        let reader = wrapped_shell(Arc::new(SecurityPolicy {
            workspace_dir: workspace.clone(),
            ..SecurityPolicy::default()
        }));
        let read = reader
            .execute(json!({"command": "cat x://../../outside/o.txt"}))
            .await
            .expect("shell tool must return a result");
        assert!(
            !read.output.as_str().contains("outside-content"),
            "a file outside the workspace must not be read: {read:?}"
        );
        assert_path_argument_blocked(&read, "read behind `://`");

        let writer = wrapped_shell(Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: workspace.clone(),
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: false,
            ..SecurityPolicy::default()
        }));
        let write = writer
            .execute(json!({
                "command": "echo pwned > x://../../outside/new.txt",
                "approved": true
            }))
            .await
            .expect("shell tool must return a result");
        assert_path_argument_blocked(&write, "write behind `://`");
        assert!(
            !outside.join("new.txt").exists(),
            "no file may be written outside the workspace"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// End-to-end regression for the shell workspace-boundary bypass: driving
    /// the REAL wrapped shell tool, a write through an in-workspace symlink
    /// pointing outside must be refused before the command runs, and nothing may
    /// be created at the target. This covers only the direct path-shaped
    /// redirect form the static scan can see; dynamic forms (scripts,
    /// expansion, races) are outside this layer.
    #[cfg(unix)]
    #[tokio::test]
    async fn shell_blocks_symlink_escape_end_to_end() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "zeroclaw_shell_e2e_symlink_escape_{}",
            uuid::Uuid::new_v4()
        ));
        let workspace = root.join("workspace");
        let outside = root.join("outside");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        // `link` inside the workspace points at the outside directory.
        symlink(&outside, workspace.join("link")).unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: workspace.clone(),
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: false,
            ..SecurityPolicy::default()
        });
        let tool = wrapped_shell(security);

        let result = tool
            .execute(json!({"command": "echo pwned > link/escape.txt", "approved": true}))
            .await
            .expect("shell tool must return a result");

        assert!(!result.success, "the escaping write must be refused");
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("Path blocked"),
            "expected a path-block error, got: {:?}",
            result.error
        );
        assert!(
            !outside.join("escape.txt").exists(),
            "no file may be written outside the workspace through the symlink"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn shell_blocks_option_assignment_path_argument() {
        let tool = wrapped_shell(test_security_with_allowed_commands(
            AutonomyLevel::Supervised,
            &["grep"],
        ));
        let result = tool
            .execute(json!({"command": format!("grep --file={} root ./src", absolute_path_outside_workspace())}))
            .await
            .expect("option-assigned forbidden path should be blocked");
        assert_path_argument_blocked(&result, "option-assigned forbidden path");
    }

    #[tokio::test]
    async fn shell_blocks_short_option_attached_path_argument() {
        let tool = wrapped_shell(test_security_with_allowed_commands(
            AutonomyLevel::Supervised,
            &["grep"],
        ));
        let result = tool
            .execute(json!({"command": format!("grep -f{} root ./src", absolute_path_outside_workspace())}))
            .await
            .expect("short option attached forbidden path should be blocked");
        assert_path_argument_blocked(&result, "short option attached forbidden path");
    }

    #[tokio::test]
    async fn shell_blocks_tilde_user_path_argument() {
        let tool = wrapped_shell(test_security_with_allowed_commands(
            AutonomyLevel::Supervised,
            &["cat"],
        ));
        let result = tool
            .execute(json!({"command": "cat ~root/.ssh/id_rsa"}))
            .await
            .expect("tilde-user path should be blocked");
        assert_path_argument_blocked(&result, "tilde-user path");
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn shell_blocks_input_redirection_path_bypass() {
        let tool = ShellTool::new(test_security(AutonomyLevel::Supervised), test_runtime());
        let result = tool
            .execute(json!({"command": "cat </etc/passwd"}))
            .await
            .expect("input redirection bypass should be blocked");
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("not allowed")
        );
    }

    fn test_security_with_env_cmd() -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: std::env::temp_dir(),
            allowed_commands: vec![env_print_command().into(), "echo".into()],
            ..SecurityPolicy::default()
        })
    }

    fn test_security_with_env_passthrough(vars: &[&str]) -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: std::env::temp_dir(),
            allowed_commands: vec![env_print_command().into()],
            shell_env_passthrough: vars.iter().map(|v| (*v).to_string()).collect(),
            ..SecurityPolicy::default()
        })
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shell_preserves_inherited_powershell_cache_path() {
        const CHILD: &str = "ZEROCLAW_SHELL_CACHE_TEST_CHILD";
        const KEY: &str = "PSModuleAnalysisCachePath";
        const VALUE: &str = r"C:\synthetic cache\ModuleAnalysisCache";

        if let Ok(case) = std::env::var(CHILD) {
            let expected = match case.as_str() {
                "present" => Some(VALUE),
                "absent" => None,
                _ => panic!("unknown cache forwarding test case"),
            };
            assert_eq!(std::env::var(KEY).ok().as_deref(), expected);
            let tool = ShellTool::new(
                test_security_with_env_cmd(),
                Arc::new(NativeRuntime::with_shell("cmd".into())),
            );
            let result = tool
                .execute(json!({"command": format!("set {KEY}"), "approved": true}))
                .await
                .unwrap();
            if let Some(value) = expected {
                assert!(result.success, "{:?}", result.error);
                assert_eq!(result.output.trim(), format!("{KEY}={value}"));
            } else {
                assert!(!result.success);
                assert!(result.output.trim().is_empty());
                assert!(result.error.as_deref().unwrap_or_default().contains(KEY));
            }
            return;
        }

        // Set the inherited value only on a separate harness process, never on
        // the shared test process. cmd reads it without touching a cache file.
        for case in ["present", "absent"] {
            let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "tools::shell::tests::shell_preserves_inherited_powershell_cache_path",
                ])
                .env(CHILD, case)
                .kill_on_drop(true);
            if case == "present" {
                child.env(KEY, VALUE);
            } else {
                child.env_remove(KEY);
            }
            let output = tokio::time::timeout(std::time::Duration::from_secs(120), child.output())
                .await
                .expect("isolated cache test timed out")
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{case}: {stdout}");
            assert!(
                stdout.contains("1 passed;"),
                "exact child test was not executed: {stdout}"
            );
        }
    }

    #[cfg(target_os = "windows")]
    fn env_print_command() -> &'static str {
        "set"
    }

    #[cfg(not(target_os = "windows"))]
    fn env_print_command() -> &'static str {
        "env"
    }

    #[cfg(target_os = "windows")]
    fn home_env_key() -> &'static str {
        "USERPROFILE"
    }

    #[cfg(not(target_os = "windows"))]
    fn home_env_key() -> &'static str {
        "HOME"
    }

    #[cfg(target_os = "windows")]
    fn absolute_path_outside_workspace() -> &'static str {
        r"C:\Windows\win.ini"
    }

    #[cfg(not(target_os = "windows"))]
    fn absolute_path_outside_workspace() -> &'static str {
        "/etc/passwd"
    }

    fn env_output_contains_key(output: &str, key: &str) -> bool {
        output.lines().any(|line| {
            line.split_once('=')
                .is_some_and(|(name, _)| env_key_eq(name, key))
        })
    }

    fn env_output_contains_assignment(output: &str, key: &str, value: &str) -> bool {
        output.lines().any(|line| {
            line.split_once('=')
                .is_some_and(|(name, actual)| env_key_eq(name, key) && actual == value)
        })
    }

    #[cfg(target_os = "windows")]
    fn env_key_eq(actual: &str, expected: &str) -> bool {
        actual.eq_ignore_ascii_case(expected)
    }

    #[cfg(not(target_os = "windows"))]
    fn env_key_eq(actual: &str, expected: &str) -> bool {
        actual == expected
    }

    /// RAII guard that restores an environment variable to its original state on drop,
    /// ensuring cleanup even if the test panics.
    struct EnvGuard {
        key: &'static str,
        original: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let original = std::env::var(key).ok();
            // SAFETY: test-only, single-threaded test runner.
            unsafe { std::env::set_var(key, value) };
            Self { key, original }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.original {
                // SAFETY: test-only, single-threaded test runner.
                Some(val) => unsafe { std::env::set_var(self.key, val) },
                // SAFETY: test-only, single-threaded test runner.
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shell_does_not_leak_api_key() {
        let _g1 = EnvGuard::set("API_KEY", "sk-test-secret-12345");
        let _g2 = EnvGuard::set("ZEROCLAW_API_KEY", "sk-test-secret-67890");

        let tool = ShellTool::new(test_security_with_env_cmd(), test_runtime());
        let result = tool
            .execute(json!({"command": env_print_command()}))
            .await
            .expect("environment print command should succeed");
        assert!(result.success);
        assert!(
            !result.output.contains("sk-test-secret-12345"),
            "API_KEY leaked to shell command output"
        );
        assert!(
            !result.output.contains("sk-test-secret-67890"),
            "ZEROCLAW_API_KEY leaked to shell command output"
        );
    }

    #[tokio::test]
    async fn shell_preserves_path_and_home_for_env_command() {
        let tool = ShellTool::new(test_security_with_env_cmd(), test_runtime());

        let result = tool
            .execute(json!({"command": env_print_command()}))
            .await
            .expect("environment print command should succeed");
        assert!(result.success);
        assert!(
            env_output_contains_key(&result.output, home_env_key()),
            "{} should be available in shell environment",
            home_env_key()
        );
        assert!(
            env_output_contains_key(&result.output, "PATH"),
            "PATH should be available in shell environment"
        );
    }

    #[tokio::test]
    #[cfg(not(target_os = "windows"))]
    async fn shell_blocks_plain_variable_expansion() {
        let tool = ShellTool::new(test_security_with_env_cmd(), test_runtime());
        let result = tool
            .execute(json!({"command": "echo $HOME"}))
            .await
            .expect("plain variable expansion should be blocked");
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .contains("not allowed")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shell_allows_configured_env_passthrough() {
        let _guard = EnvGuard::set("ZEROCLAW_TEST_PASSTHROUGH", "db://unit-test");
        let tool = ShellTool::new(
            test_security_with_env_passthrough(&["ZEROCLAW_TEST_PASSTHROUGH"]),
            test_runtime(),
        );

        let result = tool
            .execute(json!({"command": env_print_command()}))
            .await
            .expect("environment print command should succeed");
        assert!(result.success);
        assert!(env_output_contains_assignment(
            &result.output,
            "ZEROCLAW_TEST_PASSTHROUGH",
            "db://unit-test"
        ));
    }

    #[test]
    fn invalid_shell_env_passthrough_names_are_filtered() {
        let security = SecurityPolicy {
            shell_env_passthrough: vec![
                "VALID_NAME".into(),
                "BAD-NAME".into(),
                "1NOPE".into(),
                "ALSO_VALID".into(),
            ],
            ..SecurityPolicy::default()
        };
        let vars = collect_allowed_shell_env_vars(&security);
        assert!(vars.contains(&"VALID_NAME".to_string()));
        assert!(vars.contains(&"ALSO_VALID".to_string()));
        assert!(!vars.contains(&"BAD-NAME".to_string()));
        assert!(!vars.contains(&"1NOPE".to_string()));
    }

    #[tokio::test]
    async fn shell_requires_approval_for_medium_risk_command() {
        let workspace = tempfile::TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            allowed_commands: vec![medium_risk_write_base().into()],
            workspace_dir: workspace.path().to_path_buf(),
            ..SecurityPolicy::default()
        });

        let tool = ShellTool::new(security.clone(), test_runtime());
        let denied = tool
            .execute(json!({"command": medium_risk_write_command()}))
            .await
            .expect("unapproved command should return a result");
        assert!(!denied.success);
        assert!(
            denied
                .error
                .as_deref()
                .unwrap_or("")
                .contains("explicit approval")
        );

        let allowed = tool
            .execute(json!({
                "command": medium_risk_write_command(),
                "approved": true
            }))
            .await
            .expect("approved command execution should succeed");
        assert!(allowed.success, "{:?}", allowed.error);
    }

    // ── shell timeout enforcement tests ─────────────────

    #[test]
    fn shell_timeout_can_be_overridden() {
        let tool = ShellTool::new(test_security(AutonomyLevel::Supervised), test_runtime())
            .with_timeout_secs(120);
        assert_eq!(tool.timeout_secs, 120);
    }

    #[test]
    fn shell_output_limit_is_1mb() {
        assert_eq!(
            MAX_OUTPUT_BYTES, 1_048_576,
            "max output must be 1 MB to prevent OOM"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_reaps_descendants_after_timeout_or_cancellation() {
        for cancel in [false, true] {
            let workspace = tempfile::tempdir().unwrap();
            let security = Arc::new(SecurityPolicy {
                workspace_dir: workspace.path().to_path_buf(),
                ..(*unrestricted_shell_test_security()).clone()
            });
            let tool = ShellTool::new(security, test_runtime()).with_timeout_secs(if cancel {
                10
            } else {
                1
            });
            // The descendant publishes its own PID, then becomes the sleep, so
            // the PID file proves it is running and names the process to check.
            let task = zeroclaw_spawn::spawn!(async move {
                tool.execute(json!({
                    "command": "sh -c 'echo $$ > pid.tmp && mv pid.tmp descendant.pid && exec sleep 30' & wait"
                }))
                .await
            });
            let pid_file = workspace.path().join("descendant.pid");
            let pid: libc::pid_t = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(text) = std::fs::read_to_string(&pid_file) {
                        break text.trim().parse().expect("descendant PID");
                    }
                    assert!(
                        !task.is_finished(),
                        "shell exited before starting its descendant"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("shell descendant should start");

            if cancel {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            } else {
                let result = task.await.unwrap().unwrap();
                assert!(!result.success);
                assert!(result.error.unwrap().contains("timed out"));
            }
            let exited = tokio::time::timeout(Duration::from_secs(2), async {
                while descendant_running(pid) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .is_ok();
            if !exited {
                // SAFETY: kill only signals the PID the descendant reported.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            assert!(
                exited,
                "descendant {pid} survived {}",
                if cancel { "cancellation" } else { "timeout" }
            );
        }
    }

    /// True while `pid` names a live process. A killed descendant whose new
    /// parent has not reaped it yet still answers `kill(pid, 0)`, so a zombie
    /// counts as exited. Only `kill(pid, 0)` failing or `ps` reporting a
    /// zombie state counts as exited; a `ps` that fails or reports no state
    /// counts as running, and the caller's next poll repeats both checks.
    #[cfg(unix)]
    fn descendant_running(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only checks that the PID exists.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return false;
        }
        let Ok(output) = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
        else {
            return true;
        };
        let state = String::from_utf8_lossy(&output.stdout);
        let state = state.trim();
        if !output.status.success() || state.is_empty() {
            return true;
        }
        !state.starts_with('Z')
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_drains_large_stdout_while_child_runs() {
        let tool =
            ShellTool::new(unrestricted_shell_test_security(), test_runtime()).with_timeout_secs(2);
        let result = tool
            .execute(json!({
                "command": "awk 'BEGIN { for (i = 0; i < 200000; i++) printf \"x\" }'"
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "large stdout command should not time out: {:?}",
            result.error
        );
        assert_eq!(
            result.output.len(),
            200_000,
            "stdout should be drained while the child is still running"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_marks_stdout_truncated_after_limit() {
        let tool =
            ShellTool::new(unrestricted_shell_test_security(), test_runtime()).with_timeout_secs(2);
        let result = tool
            .execute(json!({
                "command": "awk 'BEGIN { for (i = 0; i < 1048600; i++) printf \"x\" }'"
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "large stdout command should complete: {:?}",
            result.error
        );
        assert!(
            result.output.ends_with("\n... [output truncated at 1MB]"),
            "stdout should retain the truncation marker after the drain cap"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_marks_stderr_truncated_after_limit() {
        let tool =
            ShellTool::new(unrestricted_shell_test_security(), test_runtime()).with_timeout_secs(2);
        let result = tool
            .execute(json!({
                "command": "awk 'BEGIN { for (i = 0; i < 1048600; i++) printf \"x\" }' 1>&2"
            }))
            .await
            .unwrap();

        assert!(
            result.success,
            "large stderr command should complete: {:?}",
            result.error
        );
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or("")
                .ends_with("\n... [stderr truncated at 1MB]"),
            "stderr should retain the truncation marker after the drain cap"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_keeps_output_when_grandchild_holds_pipe_open() {
        let tool =
            ShellTool::new(unrestricted_shell_test_security(), test_runtime()).with_timeout_secs(2);
        let result = tool
            .execute(json!({"command": "printf done; (sleep 1) &"}))
            .await
            .unwrap();

        assert!(
            result.success,
            "main shell process should complete: {:?}",
            result.error
        );
        assert!(
            result.output.contains("done"),
            "output drained before EOF should be preserved when a grandchild holds the pipe open"
        );
    }

    // ── Non-UTF8 binary output tests ────────────────────

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn decode_output_valid_utf8_roundtrips() {
        let input = "hello 世界 🌍".as_bytes();
        assert_eq!(super::decode_output(input), "hello 世界 🌍");
    }

    #[test]
    fn decode_output_invalid_utf8_is_safe() {
        // 0xFF is not valid UTF-8. Detection may select a legacy encoding,
        // but the output must remain usable and must never panic.
        let input = b"hello\xFF world";
        let result = super::decode_output(input);
        assert!(result.contains("hello"));
        assert!(result.contains("world"));
    }

    #[test]
    fn decode_output_empty_bytes_returns_empty_string() {
        assert_eq!(super::decode_output(b""), "");
    }

    #[tokio::test]
    async fn shell_blocks_rate_limited() {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            max_actions_per_hour: 0,
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        });
        let tool = wrapped_shell(security);
        let result = tool
            .execute(json!({"command": "echo test"}))
            .await
            .expect("rate-limited command should return a result");
        assert!(!result.success);
        assert!(result.error.as_deref().unwrap_or("").contains("Rate limit"));
    }

    #[tokio::test]
    async fn shell_handles_nonexistent_command() {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        });
        let tool = ShellTool::new(security, test_runtime());
        let result = tool
            .execute(json!({"command": "nonexistent_binary_xyz_12345"}))
            .await
            .unwrap();
        assert!(!result.success);
    }

    #[tokio::test]
    async fn shell_captures_stderr_output() {
        let tool = ShellTool::new(test_security(AutonomyLevel::Full), test_runtime());
        let result = tool
            .execute(json!({"command": "echo error_msg >&2"}))
            .await
            .unwrap();
        assert!(result.error.as_deref().unwrap_or("").contains("error_msg"));
    }

    #[tokio::test]
    async fn shell_record_action_budget_exhaustion() {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            max_actions_per_hour: 1,
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        });
        let tool = wrapped_shell(security);

        let r1 = tool
            .execute(json!({"command": "echo first"}))
            .await
            .unwrap();
        assert!(r1.success);

        let r2 = tool
            .execute(json!({"command": "echo second"}))
            .await
            .unwrap();
        assert!(!r2.success);
        assert!(
            r2.error.as_deref().unwrap_or("").contains("Rate limit")
                || r2.error.as_deref().unwrap_or("").contains("budget")
        );
    }

    // ── Sandbox integration tests ────────────────────────

    #[test]
    fn shell_tool_can_be_constructed_with_sandbox() {
        use crate::security::NoopSandbox;

        let sandbox: Arc<dyn Sandbox> = Arc::new(NoopSandbox);
        let tool = ShellTool::new_with_sandbox(
            test_security(AutonomyLevel::Supervised),
            test_runtime(),
            sandbox,
        );
        assert_eq!(tool.name(), "shell");
    }

    #[test]
    fn noop_sandbox_does_not_modify_command() {
        use crate::security::NoopSandbox;

        let sandbox = NoopSandbox;
        let mut cmd = std::process::Command::new("echo");
        cmd.arg("hello");

        let program_before = cmd.get_program().to_os_string();
        let args_before: Vec<_> = cmd.get_args().map(|a| a.to_os_string()).collect();

        sandbox
            .wrap_command(&mut cmd)
            .expect("wrap_command should succeed");

        assert_eq!(cmd.get_program(), program_before);
        assert_eq!(
            cmd.get_args().map(|a| a.to_os_string()).collect::<Vec<_>>(),
            args_before
        );
    }

    #[tokio::test]
    async fn shell_executes_with_sandbox() {
        use crate::security::NoopSandbox;

        let sandbox: Arc<dyn Sandbox> = Arc::new(NoopSandbox);
        let tool = ShellTool::new_with_sandbox(
            test_security(AutonomyLevel::Supervised),
            test_runtime(),
            sandbox,
        );
        let result = tool
            .execute(json!({"command": "echo sandbox_test"}))
            .await
            .expect("command with sandbox should succeed");
        assert!(result.success);
        assert!(result.output.contains("sandbox_test"));
    }

    #[cfg(all(unix, not(target_os = "android")))]
    #[tokio::test]
    async fn docker_shell_tool_preserves_container_shell_identity() {
        use crate::platform::{NativeRuntime, RuntimeAdapter};
        use crate::security::docker::DockerSandbox;
        use crate::security::{AutonomyLevel, NoopSandbox, SecurityPolicy};
        use std::collections::HashMap;
        use std::os::unix::fs::symlink;
        use std::path::PathBuf;
        use std::sync::Arc;
        use zeroclaw_api::tool::Tool;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let host_shell = root.join("host-only-shell");
        let docker = root.join("docker-recorder");
        // Decoy host shell and recorder both point at checked-in executables so
        // this test never writes a fresh executable inode.
        let decoy = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/exit-99.sh");
        symlink(&decoy, &host_shell).unwrap();
        // Only the recorder is executed; keep its bytes outside runtime writes.
        let recorder =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/docker-recorder.sh");
        symlink(recorder, &docker).unwrap();
        symlink(&host_shell, root.join("sh")).unwrap();
        symlink(&host_shell, root.join("MixedCaseShell")).unwrap();
        let path = std::env::join_paths([root.clone()]).unwrap();

        for program in [
            "sh".to_string(),
            "MixedCaseShell".to_string(),
            root.join("MixedCaseShell").to_str().unwrap().to_string(),
        ] {
            let runtime = Arc::new(NativeRuntime::with_shell(program.clone()));
            let mut host_command = runtime
                .build_shell_command_with_effective_path(
                    "echo sandbox_identity",
                    &root,
                    Some(&path),
                )
                .unwrap();
            NoopSandbox
                .wrap_shell_command(host_command.as_std_mut(), runtime.shell_program())
                .unwrap();
            assert_eq!(
                std::fs::canonicalize(host_command.as_std().get_program()).unwrap(),
                host_shell.canonicalize().unwrap()
            );

            let sandbox =
                DockerSandbox::with_launcher_for_test(docker.clone(), "alpine:latest".into(), None);
            let security = Arc::new(SecurityPolicy {
                autonomy: AutonomyLevel::Full,
                workspace_dir: root.clone(),
                allowed_commands: vec!["echo".into()],
                ..SecurityPolicy::default()
            });
            let tool = ShellTool::new_with_sandbox(security, runtime, Arc::new(sandbox))
                .with_tui_env(Some(HashMap::from([(
                    "PATH".into(),
                    path.to_str().unwrap().to_string(),
                )])));
            let result = tool
                .execute(serde_json::json!({"command": "echo sandbox_identity"}))
                .await
                .unwrap();
            assert!(result.success, "{:?}", result.error);
            let lines: Vec<_> = result.output.lines().collect();
            assert_eq!(lines.first(), Some(&"DOCKER_RECORDER"));
            let image_index = lines
                .iter()
                .position(|line| *line == "alpine:latest")
                .unwrap();
            assert_eq!(
                &lines[image_index + 1..],
                &[program.as_str(), "-c", "echo sandbox_identity"],
                "container argv must retain the configured shell, not its host symlink target"
            );
        }
    }

    // ── TUI env overlay tests ─────────────────────────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn shell_tui_env_is_passed_to_subprocess() {
        // A var that is NOT in SAFE_SHELL_ENV_VARS and NOT in passthrough —
        // it should only appear if tui_env injects it.
        let tool =
            ShellTool::new(test_security_with_env_cmd(), test_runtime()).with_tui_env(Some({
                let mut m = std::collections::HashMap::new();
                m.insert("ZC_TUI_TEST_VAR".to_string(), "tui_injected".to_string());
                m
            }));

        let result = tool
            .execute(json!({"command": env_print_command()}))
            .await
            .expect("environment print command should succeed");

        assert!(result.success);
        assert!(
            env_output_contains_assignment(&result.output, "ZC_TUI_TEST_VAR", "tui_injected"),
            "tui_env var should appear in subprocess env, got:\n{}",
            result.output
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn effective_path_resolves_independent_native_runtime_launcher() {
        use std::os::unix::fs::PermissionsExt;

        let launcher_dir = tempfile::tempdir().expect("launcher tempdir should be created");
        let launcher = launcher_dir.path().join("tui-only-shell");
        std::fs::write(
            &launcher,
            "#!/bin/sh\necho TUI_PATH_SHIM_RAN\nfor arg in \"$@\"; do echo \"arg:$arg\"; done\n",
        )
        .expect("recording shell should be written");
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))
            .expect("recording shell should be executable");
        let split_path = std::env::join_paths([
            std::path::PathBuf::new(),
            std::path::PathBuf::from("relative-decoy"),
            launcher_dir.path().to_path_buf(),
        ])
        .expect("test PATH should be joined")
        .into_string()
        .expect("test PATH should be UTF-8");

        let tool = ShellTool::new(
            unrestricted_shell_test_security(),
            Arc::new(NativeRuntime::with_shell("tui-only-shell".into())),
        )
        .with_tui_env(Some(HashMap::from([("PATH".into(), split_path)])));
        let result = tool
            .execute(json!({"command": "echo direct_tui_path"}))
            .await
            .expect("shell tool should return a result");

        assert!(
            result.success && result.output.contains("TUI_PATH_SHIM_RAN"),
            "TUI-only launcher should execute, got output={:?} error={:?}",
            result.output,
            result.error
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn effective_path_with_no_absolute_entries_fails_closed() {
        let unusable_path = std::env::join_paths([
            std::path::PathBuf::new(),
            std::path::PathBuf::from("relative-only"),
        ])
        .expect("test PATH should be joined")
        .into_string()
        .expect("test PATH should be UTF-8");
        let tool = ShellTool::new(
            unrestricted_shell_test_security(),
            Arc::new(NativeRuntime::with_shell("tui-only-shell".into())),
        )
        .with_tui_env(Some(HashMap::from([("PATH".into(), unusable_path)])));
        let result = tool
            .execute(json!({"command": "echo must_not_run"}))
            .await
            .expect("shell tool should return a failed result");

        assert!(!result.success, "unusable TUI PATH must fail closed");
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("effective child PATH")),
            "unexpected error: {:?}",
            result.error
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shell_without_tui_env_does_not_inject_extra_vars() {
        // Without tui_env, a non-safe var must NOT appear.
        let tool = ShellTool::new(test_security_with_env_cmd(), test_runtime());

        let result = tool
            .execute(json!({"command": env_print_command()}))
            .await
            .expect("environment print command should succeed");

        assert!(result.success);
        assert!(
            !result.output.contains("ZC_TUI_TEST_VAR"),
            "non-safe var must not leak without tui_env"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shell_tui_env_overrides_safe_var() {
        // tui_env wins over the process-level value for a var that is also in SAFE_SHELL_ENV_VARS.
        // This lets the TUI's PATH (e.g. with nix/brew) win over the daemon's PATH.
        let home_key = home_env_key();
        let _guard = EnvGuard::set(home_key, "daemon-home");

        let tool =
            ShellTool::new(test_security_with_env_cmd(), test_runtime()).with_tui_env(Some({
                let mut m = std::collections::HashMap::new();
                m.insert(home_key.to_string(), "tui-home".to_string());
                m
            }));

        let result = tool
            .execute(json!({"command": env_print_command()}))
            .await
            .expect("environment print command should succeed");

        assert!(
            result.success,
            "env should succeed, got output={:?} error={:?}",
            result.output, result.error
        );
        assert!(
            env_output_contains_assignment(&result.output, home_key, "tui-home"),
            "tui_env {home_key} should override daemon {home_key}, got:\n{}",
            result.output
        );
        assert!(
            !env_output_contains_assignment(&result.output, home_key, "daemon-home"),
            "daemon {home_key} must not leak through when tui_env overrides it, got:\n{}",
            result.output
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shell_tui_env_none_behaves_like_existing() {
        // with_tui_env(None) must be identical to no tui_env at all —
        // only SAFE_SHELL_ENV_VARS + passthrough reach the subprocess.
        let tool = ShellTool::new(test_security_with_env_cmd(), test_runtime()).with_tui_env(None);

        let result = tool
            .execute(json!({"command": env_print_command()}))
            .await
            .expect("environment print command should succeed");

        assert!(result.success);
        assert!(
            !result.output.contains("ZC_TUI_TEST_VAR"),
            "None tui_env must not inject anything extra"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shell_tui_env_secrets_reach_subprocess_but_not_safe_list() {
        // The whole point: secrets from the TUI env (e.g. SSH_AUTH_SOCK)
        // DO reach the subprocess via tui_env even though they are not
        // in SAFE_SHELL_ENV_VARS.
        let tool =
            ShellTool::new(test_security_with_env_cmd(), test_runtime()).with_tui_env(Some({
                let mut m = std::collections::HashMap::new();
                m.insert("SSH_AUTH_SOCK".to_string(), "/tmp/fake.sock".to_string());
                m
            }));

        // Confirm SSH_AUTH_SOCK is not in the safe list (would be a bug if it were)
        assert!(
            !SAFE_SHELL_ENV_VARS.contains(&"SSH_AUTH_SOCK"),
            "SSH_AUTH_SOCK must not be in SAFE_SHELL_ENV_VARS"
        );

        let result = tool
            .execute(json!({"command": env_print_command()}))
            .await
            .expect("environment print command should succeed");

        assert!(result.success);
        assert!(
            env_output_contains_assignment(&result.output, "SSH_AUTH_SOCK", "/tmp/fake.sock"),
            "SSH_AUTH_SOCK from tui_env must reach subprocess"
        );
    }
}

#[cfg(all(test, unix))]
mod shell_grammar_tests {
    use super::shell_grammar_test_support::{
        BASH_ONLY_HEREDOC, MispredictingRuntime, RAN_OUTSIDE_BASH, host_bash,
        host_shell_other_than_bash, wildcard_policy,
    };
    use super::*;
    use crate::platform::NativeRuntime;

    fn error_of(result: &ToolResult) -> &str {
        result.error.as_deref().unwrap_or_default()
    }

    /// A command read as bash is refused when the runtime built another
    /// shell to run it, and never spawned there.
    #[tokio::test]
    async fn a_bash_read_never_runs_in_the_shell_the_runtime_built_instead() {
        let (Some(bash), Some(other)) = (host_bash(), host_shell_other_than_bash()) else {
            eprintln!("skipping: needs bash and another POSIX shell");
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        let runtime = Arc::new(MispredictingRuntime::new(bash, other));
        let tool = ShellTool::new(Arc::new(wildcard_policy(workspace.path())), runtime.clone());
        let result = tool
            .execute(json!({"command": BASH_ONLY_HEREDOC}))
            .await
            .unwrap();
        assert!(!result.success, "{result:?}");
        assert!(
            error_of(&result).contains("checked as a bash command"),
            "{result:?}"
        );
        assert!(!result.output.contains(RAN_OUTSIDE_BASH), "{result:?}");
        assert_eq!(runtime.builds(), 1);
    }

    /// A command the policy refuses never reaches the runtime's builder
    /// (choosing the grammar resolves the program and builds nothing).
    #[tokio::test]
    async fn a_refused_command_never_reaches_the_builder() {
        let Some(other) = host_shell_other_than_bash() else {
            eprintln!("skipping: needs a POSIX shell other than bash");
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        let runtime = Arc::new(MispredictingRuntime::new(other.clone(), other));
        let tool = ShellTool::new(Arc::new(wildcard_policy(workspace.path())), runtime.clone());
        let result = tool
            .execute(json!({"command": BASH_ONLY_HEREDOC}))
            .await
            .unwrap();
        assert!(!result.success, "{result:?}");
        assert_eq!(runtime.builds(), 0);
    }

    /// A host sandbox that puts its own launcher in front of the shell, as
    /// Firejail, Bubblewrap and Seatbelt do.
    struct LauncherSandbox {
        launcher: std::path::PathBuf,
    }

    impl Sandbox for LauncherSandbox {
        fn wrap_command(&self, cmd: &mut std::process::Command) -> std::io::Result<()> {
            let mut wrapped = std::process::Command::new(&self.launcher);
            wrapped.arg(cmd.get_program()).args(cmd.get_args());
            if let Some(dir) = cmd.get_current_dir() {
                wrapped.current_dir(dir);
            }
            *cmd = wrapped;
            Ok(())
        }

        fn is_available(&self) -> bool {
            true
        }

        fn name(&self) -> &str {
            "launcher"
        }

        fn description(&self) -> &str {
            "runs the command through a launcher"
        }
    }

    /// The built program is checked before a host sandbox wraps it, so its
    /// launcher does not stand in for the shell and refuse a bash command.
    #[tokio::test]
    async fn the_built_shell_is_checked_before_a_host_sandbox_wraps_it() {
        let (Some(bash), Ok(env)) = (
            host_bash(),
            zeroclaw_config::platform::resolve_executable(OsStr::new("env")),
        ) else {
            eprintln!("skipping: needs bash and env");
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        let policy = SecurityPolicy {
            sandbox_enabled: Some(true),
            sandbox_backend: Some("firejail".into()),
            ..wildcard_policy(workspace.path())
        };
        let tool = ShellTool::new_with_sandbox(
            Arc::new(policy),
            Arc::new(NativeRuntime::with_shell(
                bash.to_string_lossy().into_owned(),
            )),
            Arc::new(LauncherSandbox { launcher: env }),
        );
        let result = tool
            .execute(json!({"command": BASH_ONLY_HEREDOC}))
            .await
            .unwrap();
        assert!(result.success, "{result:?}");
        assert!(result.output.contains("heredoc body"), "{result:?}");
        assert!(!result.output.contains(RAN_OUTSIDE_BASH), "{result:?}");
    }

    /// The forwarded `PATH`, with a directory holding `bash` linked to
    /// `target` ahead of this process's own.
    fn forwarded_path_with_bash(dir: &std::path::Path, target: &std::path::Path) -> String {
        std::os::unix::fs::symlink(target, dir.join("bash")).unwrap();
        let own = std::env::var_os("PATH").unwrap_or_default();
        let entries = std::iter::once(dir.to_path_buf())
            .chain(std::env::split_paths(&own).collect::<Vec<_>>());
        std::env::join_paths(entries)
            .unwrap()
            .into_string()
            .unwrap()
    }

    /// A bare `bash` is read as whatever it names on the TUI's forwarded
    /// `PATH`: bash's grammar when that is bash, and the portable grammar
    /// when it is a link to another shell, which would run the hidden line.
    #[tokio::test]
    async fn a_bare_bash_is_read_as_what_it_names_on_the_forwarded_path() {
        let (Some(bash), Some(other)) = (host_bash(), host_shell_other_than_bash()) else {
            eprintln!("skipping: needs bash and another POSIX shell");
            return;
        };
        for (target, runs) in [(&bash, true), (&other, false)] {
            let workspace = tempfile::tempdir().unwrap();
            let bin = tempfile::tempdir().unwrap();
            let path = forwarded_path_with_bash(bin.path(), target);
            let tool = ShellTool::new(
                Arc::new(wildcard_policy(workspace.path())),
                Arc::new(NativeRuntime::with_shell("bash".into())),
            )
            .with_tui_env(Some(HashMap::from([("PATH".to_string(), path)])));
            let result = tool
                .execute(json!({"command": BASH_ONLY_HEREDOC}))
                .await
                .unwrap();
            assert_eq!(result.success, runs, "{target:?}: {result:?}");
            assert!(!result.output.contains(RAN_OUTSIDE_BASH), "{result:?}");
            if runs {
                assert!(result.output.contains("heredoc body"), "{result:?}");
            } else {
                assert!(
                    error_of(&result).contains("security policy"),
                    "{target:?}: {result:?}"
                );
            }
        }
    }
}
