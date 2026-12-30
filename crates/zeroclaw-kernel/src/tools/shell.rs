use crate::platform::RuntimeAdapter;
use crate::security::SecurityPolicy;
use crate::security::traits::Sandbox;
use crate::tools::shell_env::{
    ForwardedEnvironment, SAFE_SHELL_ENV_VARS, command_env_snapshot, reapply_command_env,
};
use async_trait::async_trait;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::sync::Arc;
use std::time::Duration;
use zeroclaw_api::platform::is_android;
use zeroclaw_api::runtime_traits::{ShellCommandCleanup, ShellDialect};
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult, with_ephemeral_workspace_warning};
use zeroclaw_config::policy::{CommandShell, ShellTarget};

// Standalone MIT-licensed parser, copied from
// https://github.com/Mattbusel/throng/blob/9714afbaeda2af2664eabe7be4f477238c3b626e/integrations/rust/throng_counts.rs
mod throng_counts;
mod throng_verification;

/// Maximum output size in bytes (1MB).
const MAX_OUTPUT_BYTES: usize = 1_048_576;
const POST_EXIT_DRAIN: Duration = Duration::from_millis(250);
const RUNTIME_CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);
const CHILD_CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);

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

// The host broker executes outside OS sandboxes. Never pass that capability
// through a sandbox, including values supplied by passthrough/TUI overlays.
pub(super) fn configure_task_ssh_environment(
    cmd: &mut tokio::process::Command,
    sandbox: &dyn Sandbox,
    runtime_name: &str,
    task: Option<zeroclaw_tools::task_ssh::SshTask>,
) {
    for name in [
        "ZEROCLAW_SSH_TASK",
        "ZEROCLAW_SSH_STATE_DIR",
        "ZEROCLAW_SSH_TASK_HELPER",
    ] {
        cmd.env_remove(name);
    }
    if sandbox.name() == "none"
        && runtime_name == "native"
        && let Some(task) = task
    {
        cmd.env("ZEROCLAW_SSH_TASK", task.id);
        cmd.env("ZEROCLAW_SSH_STATE_DIR", task.state_dir);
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

/// Copy the allowlisted shell environment into a child command that has just
/// been cleared.
fn apply_allowed_shell_env_vars(cmd: &mut tokio::process::Command, security: &SecurityPolicy) {
    let names = collect_allowed_shell_env_vars(security);
    apply_shell_env_vars(cmd, &names, |name| std::env::var(name).ok());
}

/// [`apply_allowed_shell_env_vars`] with the values supplied, so a test can
/// prove what a real child receives for the Windows allowlist on every
/// platform without mutating the test process environment.
fn apply_shell_env_vars(
    cmd: &mut tokio::process::Command,
    names: &[String],
    lookup: impl Fn(&str) -> Option<String>,
) {
    for name in names {
        if let Some(value) = lookup(name) {
            cmd.env(name, value);
        }
    }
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

/// Name of the environment variable that carries the caller-visible session
/// ID into shell tools.
pub(crate) const SESSION_ID_ENV_VAR: &str = "ZEROCLAW_SESSION_ID";

fn get_session_id() -> Option<String> {
    zeroclaw_api::TOOL_LOOP_SESSION_ID
        .try_with(Clone::clone)
        .ok()
        .flatten()
        .or_else(|| {
            zeroclaw_api::TOOL_LOOP_SESSION_KEY
                .try_with(Clone::clone)
                .ok()
                .flatten()
        })
        .filter(|key| !key.is_empty())
}

/// The runtime kind `runtime` is. Only the Docker runtime starts its commands
/// in a container of their own.
#[doc(hidden)]
pub fn adapter_runtime_kind(runtime: &dyn RuntimeAdapter) -> zeroclaw_config::schema::RuntimeKind {
    if runtime.isolates_commands() {
        zeroclaw_config::schema::RuntimeKind::Docker
    } else {
        zeroclaw_config::schema::RuntimeKind::Native
    }
}

/// The shell sandbox of a registry whose configuration names another
/// `[runtime] kind` than the adapter that would start its commands. A
/// published change to that setting reaches configurations before a reload
/// rebuilds the adapters that callers hold, and a sandbox chosen for one kind
/// does not confine a command the other kind starts: a configuration that says
/// Docker leaves isolation to a container a native adapter never starts, and
/// the reverse wraps one container launcher in another. Every command this
/// sandbox is asked to wrap is refused, in both directions, until a reload
/// rebuilds the adapter. Nothing else is: the sandbox initializes, so the
/// registry is built and its other tools work.
struct MismatchedRuntimeSandbox {
    built: zeroclaw_config::schema::RuntimeKind,
    configured: zeroclaw_config::schema::RuntimeKind,
}

impl MismatchedRuntimeSandbox {
    fn refusal(&self) -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            crate::i18n::get_required_cli_string_with_args(
                "tool-shell-runtime-kind-mismatch",
                &[
                    ("built", self.built.as_wire()),
                    ("configured", self.configured.as_wire()),
                ],
            ),
        )
    }
}

impl Sandbox for MismatchedRuntimeSandbox {
    fn wrap_command(&self, _cmd: &mut std::process::Command) -> std::io::Result<()> {
        Err(self.refusal())
    }

    fn allows_unwrapped_runtime_cleanup(&self) -> bool {
        // No command gets past `wrap_command`, so there is never anything to
        // clean up. Answering `false` would only make the shell tool give the
        // cleanup as its reason, not the mismatch.
        true
    }

    fn is_available(&self) -> bool {
        false
    }

    fn name(&self) -> &str {
        "runtime-mismatch"
    }

    fn description(&self) -> &str {
        "The runtime adapter and the configured runtime kind disagree; commands are blocked"
    }
}

/// The sandbox for an agent's shell commands when `runtime` starts them and
/// `configured` is the `[runtime] kind` of the configuration at hand:
/// [`agent_shell_sandbox`] when the two agree, and a sandbox that refuses
/// every command when they do not.
#[doc(hidden)]
pub fn agent_shell_sandbox_for_runtime(
    security: &SecurityPolicy,
    risk_profile: &zeroclaw_config::schema::RiskProfileConfig,
    configured: zeroclaw_config::schema::RuntimeKind,
    runtime: &dyn RuntimeAdapter,
) -> Arc<dyn Sandbox> {
    let built = adapter_runtime_kind(runtime);
    if built == configured {
        agent_shell_sandbox(security, risk_profile, configured)
    } else {
        Arc::new(MismatchedRuntimeSandbox { built, configured })
    }
}

/// A shell sandbox together with the runtime kind it was chosen for, as the
/// tool factory hands it to the assembly for the agent's skill tools.
#[derive(Clone)]
pub(crate) struct ShellSandboxChoice {
    pub(crate) sandbox: Arc<dyn Sandbox>,
    pub(crate) chosen_for: zeroclaw_config::schema::RuntimeKind,
}

impl ShellSandboxChoice {
    /// The sandbox, for a command `runtime` starts: the chosen one when
    /// `runtime` is of the kind it was chosen for, and otherwise one that
    /// refuses every command.
    pub(crate) fn for_runtime(self, runtime: &dyn RuntimeAdapter) -> Arc<dyn Sandbox> {
        let built = adapter_runtime_kind(runtime);
        if built == self.chosen_for {
            self.sandbox
        } else {
            Arc::new(MismatchedRuntimeSandbox {
                built,
                configured: self.chosen_for,
            })
        }
    }
}

/// What an agent's policy tells its sandbox besides the workspace: the extra
/// roots it opens, and the paths it forbids, each as an absolute path.
fn sandbox_roots(security: &SecurityPolicy) -> crate::security::SandboxExtraRoots {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from);
    let forbidden = security
        .forbidden_paths
        .iter()
        .map(|raw| {
            if let Some(rest) = raw.strip_prefix("~/") {
                match &home {
                    Some(home) => home.join(rest),
                    None => std::path::PathBuf::from(raw),
                }
            } else if raw == "~" {
                home.clone()
                    .unwrap_or_else(|| std::path::PathBuf::from(raw))
            } else {
                // Relative deny entries resolve against the workspace, as
                // the application-layer policy resolves them.
                security.workspace_dir.join(raw)
            }
        })
        .collect();
    crate::security::SandboxExtraRoots {
        read_write: security.allowed_roots.clone(),
        read_only: security.allowed_roots_read_only.clone(),
        write_only: security.allowed_roots_write_only.clone(),
        forbidden,
    }
}

/// The sandbox an agent's shell commands run under: the backend its risk
/// profile selects, given its policy's workspace, extra roots and forbidden
/// paths. These are the inputs the production tool registry builds the shell
/// tool's sandbox from, so a caller outside the registry gets the same one. It
/// refuses to wrap a command while a host task SSH broker is in reach of an
/// OS sandbox, for the registry's tools and for a scheduled shell job alike.
pub fn agent_shell_sandbox(
    security: &SecurityPolicy,
    risk_profile: &zeroclaw_config::schema::RiskProfileConfig,
    runtime_kind: zeroclaw_config::schema::RuntimeKind,
) -> Arc<dyn Sandbox> {
    let sandbox = crate::security::create_sandbox(
        &risk_profile.sandbox_config(),
        &crate::security::policy::SandboxPolicy::from_risk_profile(
            risk_profile,
            &security.workspace_dir,
        ),
        runtime_kind,
        Some(&security.workspace_dir),
        &sandbox_roots(security),
    );
    Arc::new(super::task_ssh_sandbox::TaskSshSandbox::new(sandbox))
}

/// A command whose path arguments were checked against the workspace its
/// child will run in. Only [`GuardedShell::check_paths`] makes one, so
/// [`GuardedShell::build`] cannot be reached without that check.
pub struct WorkspaceCheckedCommand<'c> {
    command: &'c str,
    shell: CommandShell,
}

/// Why [`GuardedShell::build`] produced no child.
pub enum GuardedShellError {
    /// The runtime could not build the command.
    Build(anyhow::Error),
    /// The runtime built a program other than the shell the command was
    /// checked in.
    WrongShell(String),
    /// The sandbox could not wrap the command.
    Sandbox(std::io::Error),
}

/// The one guarded way to turn a shell command into a child process on an
/// agent's behalf. The shell tool, skill shell tools and scheduled shell jobs
/// all spawn through it, so each child runs in the policy's workspace (the
/// directory its path arguments were checked against), inside the agent's
/// sandbox, with an environment rebuilt from [`SAFE_SHELL_ENV_VARS`] and the
/// profile's `shell_env_passthrough` instead of the daemon's.
pub struct GuardedShell<'a> {
    security: &'a SecurityPolicy,
    runtime: &'a dyn RuntimeAdapter,
    sandbox: &'a Arc<dyn Sandbox>,
    /// Environment a connected client forwarded for this session. It is laid
    /// over the safe list, and its `PATH` is the one the shell is resolved on.
    forwarded_env: Option<&'a HashMap<String, String>>,
}

/// A checked command as the runtime built it, held to the shell it was checked
/// in and not yet in the sandbox. Only [`GuardedShell::confine`] makes a child
/// of it. The shell tool reads it in between, because the runtime's cleanup for
/// a command has to be taken before the sandbox replaces its launcher.
struct UnconfinedCommand {
    command: tokio::process::Command,
}

impl<'a> GuardedShell<'a> {
    /// Skill and cron commands never receive a forwarded client environment.
    pub fn new(
        security: &'a SecurityPolicy,
        runtime: &'a dyn RuntimeAdapter,
        sandbox: &'a Arc<dyn Sandbox>,
    ) -> Self {
        Self {
            security,
            runtime,
            sandbox,
            forwarded_env: None,
        }
    }

    fn effective_path(&self) -> Option<&'a OsStr> {
        self.forwarded_env
            .and_then(|env| env.get("PATH"))
            .map(OsStr::new)
    }

    /// The grammar the policy reads a command in: that of the program this
    /// runtime resolves on the child's `PATH`. Nothing is built.
    pub fn command_shell(&self) -> CommandShell {
        self.security.command_shell(self.target())
    }

    /// The program this runtime resolves on the child's `PATH`, and the
    /// dialect it reads commands in.
    pub fn target(&self) -> ShellTarget<'a> {
        ShellTarget::of(self.runtime, self.effective_path())
    }

    /// Refuse a path argument that leaves the workspace once resolved from
    /// it, following in-workspace symlinks, read in `shell`. `Err` names the
    /// path.
    pub fn check_paths<'c>(
        &self,
        command: &'c str,
        shell: CommandShell,
    ) -> Result<WorkspaceCheckedCommand<'c>, String> {
        match self
            .security
            .forbidden_workspace_path_argument_in(command, shell)
        {
            Some(path) => Err(path),
            None => Ok(WorkspaceCheckedCommand { command, shell }),
        }
    }

    /// Build the child for a checked command: in the workspace, held to the
    /// shell it was checked in, wrapped by the sandbox, and with the
    /// environment rebuilt.
    pub async fn build(
        &self,
        checked: WorkspaceCheckedCommand<'_>,
    ) -> Result<tokio::process::Command, GuardedShellError> {
        let built = self.build_unconfined(checked)?;
        self.confine(built).await
    }

    /// The first half of [`Self::build`]: the runtime builds the command in the
    /// workspace, and the policy holds it to the shell it was checked in.
    fn build_unconfined(
        &self,
        checked: WorkspaceCheckedCommand<'_>,
    ) -> Result<UnconfinedCommand, GuardedShellError> {
        // Host task SSH and OS-sandboxed commands are mutually exclusive in a
        // daemon. The agent's own sandbox refuses this when it wraps. One a
        // caller built another way is held to the rule here, before anything
        // is built.
        if let Some(refusal) = super::task_ssh_sandbox::os_sandbox_refusal(self.sandbox.as_ref()) {
            return Err(GuardedShellError::Sandbox(refusal));
        }
        let command = self
            .runtime
            .build_shell_command_with_effective_path(
                checked.command,
                &self.security.workspace_dir,
                self.effective_path(),
            )
            .map_err(GuardedShellError::Build)?;

        // Hold the built program to the grammar the command was checked in,
        // before a host sandbox replaces it with its own launcher.
        self.security
            .confirm_built_shell(checked.shell, command.as_std().get_program())
            .map_err(GuardedShellError::WrongShell)?;
        Ok(UnconfinedCommand { command })
    }

    /// The second half of [`Self::build`]: the sandbox wraps the command, and
    /// its environment is rebuilt.
    async fn confine(
        &self,
        built: UnconfinedCommand,
    ) -> Result<tokio::process::Command, GuardedShellError> {
        let UnconfinedCommand { command: mut cmd } = built;

        // `command_env_snapshot` explains why the runtime builder's own
        // variables must survive. Capture them before the sandbox wrap and the
        // environment reset below, and restore them once the child
        // environment has been rebuilt.
        let builder_env = command_env_snapshot(&cmd);

        // Apply sandbox wrapping before execution.
        // The Sandbox trait operates on std::process::Command, so use as_std_mut
        // to get a mutable reference to the underlying command.
        // Wrapping can start a program, such as `firejail --help`, and wait for
        // it. The caller can share its task with other work, as the scheduler's
        // jobs do, so this happens on a blocking thread. That thread does not
        // see the caller's task: the host task SSH rule, which looks at it, was
        // applied in `build_unconfined`.
        let sandbox = Arc::clone(self.sandbox);
        let shell_program = self.runtime.shell_program().map(OsStr::to_owned);
        let span = ::zeroclaw_log::Span::current();
        let wrap = move || {
            span.in_scope(|| sandbox.wrap_shell_command(cmd.as_std_mut(), shell_program.as_deref()))
                .map(|()| cmd)
        };
        // The shell tool can hold the runtime's cleanup for this command by
        // now, and a caller cancelled while it waits here would drop it. Only a
        // sandbox that leaves the runtime's launcher alone allows such a
        // cleanup, and its wrap has nothing to wait for.
        let wrapped = if self.sandbox.allows_unwrapped_runtime_cleanup() {
            wrap()
        } else {
            tokio::task::spawn_blocking(wrap)
                .await
                .unwrap_or_else(|error| Err(std::io::Error::other(error)))
        };
        let mut cmd = wrapped.map_err(GuardedShellError::Sandbox)?;

        // Clear the environment to prevent leaking API keys and other secrets
        // (CWE-200), then re-add only safe, functional variables. This follows
        // the wrap, so a launcher that replaced the command starts clean too.
        cmd.env_clear();
        apply_allowed_shell_env_vars(&mut cmd, self.security);

        // Injected after env_clear so it survives; absent when the turn is unscoped.
        if let Some(session_id) = get_session_id() {
            cmd.env(SESSION_ID_ENV_VAR, session_id);
        }

        // Overlay the forwarded env on top of the safe-env snapshot. It wins
        // on conflict — the user's real PATH etc. should take precedence over
        // whatever the daemon process inherited.
        if let Some(forwarded_env) = self.forwarded_env {
            for (k, v) in forwarded_env {
                cmd.env(k, v);
            }
        }

        // Restore after the client overlay: neither the passthrough nor a
        // client can undo what the runtime set or removed.
        reapply_command_env(&mut cmd, builder_env);

        // Nor can they hand over a task SSH identity. The shell tool gives a
        // command its own turn's afterwards, when it may have one.
        configure_task_ssh_environment(&mut cmd, self.sandbox.as_ref(), self.runtime.name(), None);

        // Android: platform tools (sh, getprop, am, dumpsys, content, pm, ...)
        // live in /system/bin and /system/xbin. The cleared+rebuilt PATH above
        // may omit them, leaving the shell unable to resolve any platform tool.
        // Detect Android at runtime (works for bionic and musl builds).
        if is_android() {
            let ambient = std::env::var("PATH").unwrap_or_default();
            let forwarded_path = self
                .forwarded_env
                .and_then(|env| env.get("PATH"))
                .map(String::as_str);
            cmd.env("PATH", android_child_path(forwarded_path, &ambient));
        }

        Ok(cmd)
    }
}

/// How the shell tool reports a command the guarded shell did not build.
fn guarded_shell_failure(error: GuardedShellError) -> anyhow::Result<ToolResult> {
    let error = match error {
        GuardedShellError::Build(e) => {
            super::runtime_command_error::format_runtime_command_error(&e)
        }
        GuardedShellError::WrongShell(reason) => reason,
        GuardedShellError::Sandbox(e) => {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "shell tool: sandbox wrap_command failed"
            );
            return Err(anyhow::Error::msg(format!("Sandbox error: {e}")));
        }
    };
    Ok(ToolResult {
        success: false,
        output: ToolOutput::default(),
        error: Some(error),
    })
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
        let guarded = GuardedShell {
            security: self.security.as_ref(),
            runtime: self.runtime.as_ref(),
            sandbox: &self.sandbox,
            forwarded_env: self.tui_env.as_deref(),
        };
        // The policy reads the command in the grammar of the program this
        // runtime will resolve on that `PATH`. Nothing is built until the
        // policy accepts the command.
        let target = guarded.target();
        let shell = self.security.command_shell(target);

        match self.security.validate_command_execution_in_dir(
            command,
            approved,
            shell,
            &self.security.workspace_dir,
        ) {
            Ok(_) => {}
            Err(reason) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(super::runtime_command_error::format_command_policy_error(
                        reason,
                    )),
                });
            }
        }

        // Own the workspace-resolving forbidden-path scan here, dialect-aware,
        // rather than relying on an outer generic path guard that defaults to
        // POSIX. This keeps symlink-escape hardening while allowing cmd.exe's
        // null device only on the native Windows execution path.
        let checked = match guarded.check_paths(command, shell) {
            Ok(checked) => checked,
            Err(path) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(format!("Path blocked by security policy: {path}")),
                });
            }
        };

        // A shared host broker must not be reachable from an OS sandbox,
        // even by discovering its socket in a shared directory such as /tmp.
        if self.sandbox.name() != "none"
            && (super::task_ssh_sandbox::host_broker_configured()
                || zeroclaw_tools::task_ssh::current().is_some())
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(crate::i18n::get_required_cli_string(
                    "tool-shell-ssh-broker-sandbox-unsupported",
                )),
            });
        }

        // Execute with timeout to prevent hanging commands.
        if let Some(error) = super::runtime_command_error::memory_watchdog_support_error(
            self.security.shell_max_memory_mb,
            self.runtime.name(),
            self.sandbox.name(),
        ) {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error),
            });
        }
        // Build in the workspace, confirm the shell, wrap in the sandbox and
        // rebuild the environment, in that order, through the guarded path
        // the skill shell tools and scheduled shell jobs share.
        let built = match guarded.build_unconfined(checked) {
            Ok(built) => built,
            Err(error) => return guarded_shell_failure(error),
        };

        let cleanup = match self.runtime.shell_command_cleanup(&built.command) {
            Ok(cleanup) => cleanup,
            Err(error) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(crate::i18n::get_required_cli_string_with_args(
                        "tool-shell-cleanup-prepare-failed",
                        &[("error", &error.to_string())],
                    )),
                });
            }
        };

        // A runtime-owned resource needs its own cleanup protocol. It cannot
        // use the native ManagedChild watchdog without losing that ownership.
        if cleanup.is_some() && self.security.shell_max_memory_mb != 0 {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(crate::i18n::get_required_cli_string(
                    "tool-shell-memory-unsupported",
                )),
            });
        }

        if cleanup.is_some() && !self.sandbox.allows_unwrapped_runtime_cleanup() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(crate::i18n::get_required_cli_string(
                    "tool-shell-cleanup-sandbox-unsupported",
                )),
            });
        }

        let mut cmd = match guarded.confine(built).await {
            Ok(cmd) => cmd,
            Err(error) => return guarded_shell_failure(error),
        };
        // The task SSH boundary sanitizes credentials before the command is
        // spawned.
        configure_task_ssh_environment(
            &mut cmd,
            self.sandbox.as_ref(),
            self.runtime.name(),
            zeroclaw_tools::task_ssh::current(),
        );

        let mut result = if let Some(cleanup) = cleanup {
            let timeout_secs = self.timeout_secs;
            prepare_shell_command(&mut cmd);
            let child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(format!("Failed to spawn command: {e}")),
                    });
                }
            };

            let (cancel, cancelled) = tokio::sync::oneshot::channel();
            let execution = wait_for_shell_command(
                child,
                cmd,
                timeout_secs,
                cleanup,
                cancelled,
                (command.to_owned(), target.dialect),
            );
            // Dropping the caller closes `cancel`, but does not abort the
            // resource owner. It removes the runtime resource before reaping
            // the local launcher, including while Docker is still creating it.
            let result = zeroclaw_spawn::spawn!(execution).await.map_err(|error| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(serde_json::json!({"error_key": "shell_execution_task_failed", "error": error.to_string()})),
                    "shell execution task failed"
                );
                anyhow::Error::msg(crate::i18n::get_required_cli_string_with_args(
                    "tool-shell-worker-failed",
                    &[("error", &error.to_string())],
                ))
            })?;
            // Keep `cancel` alive across `.await`; dropping the caller closes the
            // channel and signals cancellation to the detached cleanup owner.
            drop(cancel);

            result
        } else {
            capture_shell_command(
                cmd,
                self.timeout_secs,
                self.security.shell_max_memory_mb,
                Some((command, target.dialect)),
            )
            .await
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

/// Shared command boundary for built-in and skill shell tools. Output remains
/// bounded independently of the child's resident-memory threshold.
#[doc(hidden)]
pub async fn run_shell_command(
    cmd: tokio::process::Command,
    timeout_secs: u64,
    memory_mb: u64,
) -> ToolResult {
    capture_shell_command(cmd, timeout_secs, memory_mb, None).await
}

/// Runner counts for SOP bindings. Never infer command success from output.
fn test_summary(command: &str, stdout: &str, stderr: &str) -> Option<serde_json::Value> {
    if command.contains([';', '|', '&', '\n', '`', '$']) {
        return None;
    }
    let mut words = command.split_whitespace();
    let runner = match words.next()? {
        "cargo" if words.next()? == "test" => "cargo test",
        "python" | "python3" if words.next()? == "-m" => words.next()?,
        "npx" | "pnpm" | "yarn" | "bunx" => words.next()?,
        name => name,
    };
    let counts = throng_counts::parse_counts(runner, stdout, stderr)?;
    Some(json!({"test_summary": {
        "runner": runner, "passed": counts.passed, "failed": counts.failed,
        "ignored": counts.ignored, "filtered": counts.filtered,
    }}))
}

fn prepare_shell_command(cmd: &mut tokio::process::Command) {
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
}

async fn capture_shell_command(
    mut cmd: tokio::process::Command,
    timeout_secs: u64,
    memory_mb: u64,
    command: Option<(&str, ShellDialect)>,
) -> ToolResult {
    prepare_shell_command(&mut cmd);

    let mut child = match super::subprocess_memory::ManagedChild::spawn(cmd, memory_mb) {
        Ok(child) => child,
        Err(error) => {
            return ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Failed to spawn command: {error}")),
            };
        }
    };
    #[cfg(unix)]
    let group_guard = ChildGroupGuard::new(child.id());
    let stdout_drain = spawn_drain(child.stdout().take(), MAX_OUTPUT_BYTES);
    let stderr_drain = spawn_drain(child.stderr().take(), MAX_OUTPUT_BYTES);
    let wait = tokio::time::timeout(
        Duration::from_secs(timeout_secs),
        child.wait_with_memory(memory_mb),
    )
    .await;

    let error = match wait {
        Ok(Ok(status)) => {
            // Reaping invalidates group ownership. Never signal this PID again.
            #[cfg(unix)]
            group_guard.disarm();
            let (stdout_capture, stderr_capture) =
                tokio::join!(finish_drain(stdout_drain), finish_drain(stderr_drain));
            return completed_shell_result(status, stdout_capture, stderr_capture, command);
        }
        Ok(Err(error)) => super::runtime_command_error::format_memory_wait_error(&error),
        Err(_) => format!("Command timed out after {timeout_secs}s and was killed"),
    };
    // Kill the still-owned group before reaping its leader. The Windows child
    // wrapper terminates its owned Job Object through start_kill.
    #[cfg(unix)]
    drop(group_guard);
    let _ = child.start_kill();
    let _ = tokio::time::timeout(CHILD_CLEANUP_TIMEOUT, child.wait()).await;
    let (stdout_capture, stderr_capture) =
        tokio::join!(finish_drain(stdout_drain), finish_drain(stderr_drain));
    partial_shell_result(error, stdout_capture, stderr_capture)
}

fn completed_shell_result(
    status: std::process::ExitStatus,
    stdout_capture: DrainOutput,
    stderr_capture: DrainOutput,
    command: Option<(&str, ShellDialect)>,
) -> ToolResult {
    let stdout = decode_capture_with_marker(&stdout_capture, "\n... [output truncated at 1MB]");
    let stderr = decode_capture_with_marker(&stderr_capture, "\n... [stderr truncated at 1MB]");
    let success = status.success();
    // On failure, put the exit status plus stderr (or stdout if
    // stderr is empty) into `error`. Leaving `error` empty made
    // run logs show `"error":""` and hid the command's diagnostic
    // from the model. When stdout is used as the failure detail,
    // clear `output` so the dispatcher does not fold a duplicate
    // copy into the model-visible text.
    let used_stdout_as_error =
        !success && stderr.trim_end().is_empty() && !stdout.trim_end().is_empty();
    let mut output = if used_stdout_as_error {
        ToolOutput::default()
    } else {
        ToolOutput::text(stdout.clone())
    };
    let mut error = if success {
        (!stderr.is_empty()).then_some(stderr.clone())
    } else {
        Some(format_shell_failure_error(status, &stderr, &stdout))
    };
    if stdout_capture.complete
        && stderr_capture.complete
        && !stdout_capture.truncated
        && !stderr_capture.truncated
        && stdout.len() <= MAX_OUTPUT_BYTES
        && stderr.len() <= MAX_OUTPUT_BYTES
        && let Some((command, dialect)) = command
    {
        let counts = test_summary(command, &stdout, &stderr);
        let is_runner_summary = counts.is_some();
        let observation = if let Some(mut data) = counts {
            let hint = throng_verification::test_observation(&mut data, success);
            Some((data, hint))
        } else {
            status.code().and_then(|code| {
                throng_verification::proof_observation(command, dialect, &stdout, code)
            })
        };
        if let Some((data, hint)) = observation {
            let mut text = output.into_string();
            if let Some(hint) = hint {
                if !success {
                    if let Some(detail) = &mut error {
                        detail.push_str("\n\n");
                        detail.push_str(&hint.message());
                    }
                } else if is_runner_summary {
                    // Keep Throng's machine-readable JSONL stdout intact.
                    text.push_str("\n\n");
                    text.push_str(&hint.message());
                }
            }
            output = ToolOutput::json_with_text(data, text);
        }
    }
    ToolResult {
        success,
        output,
        error,
    }
}

fn partial_shell_result(
    mut error: String,
    stdout_capture: DrainOutput,
    stderr_capture: DrainOutput,
) -> ToolResult {
    let stdout = decode_capture_with_marker(&stdout_capture, "\n... [output truncated at 1MB]");
    let stderr = decode_capture_with_marker(&stderr_capture, "\n... [stderr truncated at 1MB]");
    if !stderr.is_empty() {
        error.push('\n');
        error.push_str(&stderr);
    }
    ToolResult {
        success: false,
        output: stdout.into(),
        error: Some(error),
    }
}

enum ShellCommandExit {
    Finished(std::io::Result<std::process::ExitStatus>),
    TimedOut,
    Cancelled,
}

async fn wait_for_shell_command(
    mut child: tokio::process::Child,
    process: tokio::process::Command,
    timeout_secs: u64,
    mut cleanup: Box<dyn ShellCommandCleanup>,
    cancelled: tokio::sync::oneshot::Receiver<()>,
    command: (String, ShellDialect),
) -> ToolResult {
    let stdout_drain = spawn_drain(child.stdout.take(), MAX_OUTPUT_BYTES);
    let stderr_drain = spawn_drain(child.stderr.take(), MAX_OUTPUT_BYTES);
    let exit = tokio::select! {
        status = child.wait() => ShellCommandExit::Finished(status),
        _ = tokio::time::sleep(Duration::from_secs(timeout_secs)) => ShellCommandExit::TimedOut,
        _ = cancelled => ShellCommandExit::Cancelled,
    };
    let needs_cleanup =
        !matches!(&exit, ShellCommandExit::Finished(Ok(status)) if status.success());

    // Keep draining through resource cleanup and launcher termination; stopping
    // the readers early both loses diagnostics and can obstruct a child exit.
    let cleanup_error = if needs_cleanup {
        let removal = tokio::time::timeout(
            RUNTIME_CLEANUP_TIMEOUT,
            cleanup.cleanup(&mut child, &process),
        )
        .await;
        let error = match removal {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error.to_string()),
            Err(_) => Some(crate::i18n::get_required_cli_string_with_args(
                "tool-shell-cleanup-timed-out",
                &[("seconds", &RUNTIME_CLEANUP_TIMEOUT.as_secs().to_string())],
            )),
        };
        if let Some(error) = &error {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(serde_json::json!({"error_key": "shell_runtime_cleanup_failed", "error": error})),
                "shell runtime resource cleanup failed"
            );
        }
        // Cleanup may have reaped the launcher. Resolve its still-owned
        // PID now, and signal its host helpers before the final wait.
        #[cfg(unix)]
        drop(ChildGroupGuard::new(child.id()));
        let _ = child.start_kill();
        let _ = tokio::time::timeout(POST_EXIT_DRAIN, child.wait()).await;
        error
    } else {
        None
    };
    let (stdout_capture, stderr_capture) =
        tokio::join!(finish_drain(stdout_drain), finish_drain(stderr_drain));

    let (error, preserve_command_error) = match exit {
        ShellCommandExit::Finished(Ok(status)) => {
            let mut result = completed_shell_result(
                status,
                stdout_capture,
                stderr_capture,
                Some((&command.0, command.1)),
            );
            if let Some(error) = cleanup_error {
                result.error = Some(format_cleanup_failure_error(
                    true,
                    result.error.take(),
                    &error,
                ));
            }
            return result;
        }
        ShellCommandExit::Finished(Err(error)) => {
            (format!("Failed to execute command: {error}"), true)
        }
        ShellCommandExit::TimedOut => (
            format!("Command timed out after {timeout_secs}s and was killed"),
            false,
        ),
        ShellCommandExit::Cancelled => (
            crate::i18n::get_required_cli_string("tool-shell-cancelled"),
            false,
        ),
    };
    // An unconfirmed removal must never claim the runtime-owned resource was
    // killed. Attach bounded stderr after choosing the cleanup diagnostic.
    let error = match cleanup_error {
        Some(cleanup_error) => {
            format_cleanup_failure_error(preserve_command_error, Some(error), &cleanup_error)
        }
        None => error,
    };
    partial_shell_result(error, stdout_capture, stderr_capture)
}

fn format_cleanup_failure_error(
    preserve_command_error: bool,
    previous_error: Option<String>,
    cleanup_error: &str,
) -> String {
    let cleanup_message = crate::i18n::get_required_cli_string_with_args(
        "tool-shell-cleanup-failed",
        &[("error", cleanup_error)],
    );
    match (preserve_command_error, previous_error) {
        (true, Some(existing)) if !existing.trim().is_empty() => {
            format!("{existing}\n{cleanup_message}")
        }
        _ => cleanup_message,
    }
}

struct DrainHandle {
    task: tokio::task::JoinHandle<()>,
    output: Arc<std::sync::Mutex<DrainOutput>>,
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

fn decode_capture_with_marker(capture: &DrainOutput, marker: &str) -> String {
    let mut output = decode_capture(capture);
    if capture.truncated || output.len() > MAX_OUTPUT_BYTES {
        append_truncation_marker(&mut output, marker);
    }
    output
}

fn spawn_drain<R>(reader: Option<R>, cap: usize) -> DrainHandle
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let output = Arc::new(std::sync::Mutex::new(DrainOutput::default()));
    let shared = Arc::clone(&output);
    let task = zeroclaw_spawn::spawn!(async move {
        drain_capped_into(reader, cap, shared).await;
    });
    DrainHandle { task, output }
}

async fn finish_drain(mut drain: DrainHandle) -> DrainOutput {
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

async fn drain_capped_into<R>(
    reader: Option<R>,
    cap: usize,
    output: Arc<std::sync::Mutex<DrainOutput>>,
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

/// Doubles for the regressions that hold every [`GuardedShell`] caller (the
/// shell tool, skill shell tools and scheduled shell jobs) to the sandbox it
/// is given and to the environment it rebuilds.
#[cfg(all(any(test, feature = "test-util"), unix))]
#[doc(hidden)]
pub mod guarded_spawn_test_support {
    use crate::security::traits::Sandbox;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    /// The line [`RecordingLauncherSandbox`]'s launcher prints first.
    pub const SANDBOX_LAUNCHER_RAN: &str = "SANDBOX_LAUNCHER_RAN";

    /// Set, in a child test process, to the name of the one test it runs.
    const CHILD_TEST_MARKER: &str = "ZEROCLAW_GUARDED_SPAWN_CHILD_TEST";

    /// Give a test variables the daemon holds without changing this
    /// process's environment, which other tests read concurrently: run the
    /// test `test_name` (its path in this test binary) again in a child test
    /// process started with `vars` in its environment, and assert that the
    /// child ran exactly that test and it passed.
    ///
    /// Returns `true` in the calling test, which then has nothing left to do,
    /// and `false` in the child, which goes on to run the test body.
    pub async fn run_in_child_with_env(test_name: &str, vars: &[(&str, &str)]) -> bool {
        if std::env::var(CHILD_TEST_MARKER).as_deref() == Ok(test_name) {
            return false;
        }
        let output = tokio::process::Command::new(
            std::env::current_exe().expect("the test binary has a path"),
        )
        .args([test_name, "--exact", "--test-threads=1"])
        .env(CHILD_TEST_MARKER, test_name)
        .envs(vars.iter().copied())
        .output()
        .await
        .expect("the child test process should start");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "child test {test_name} failed\n{stdout}\n{stderr}"
        );
        assert!(
            stdout.contains("running 1 test")
                && stdout.contains(&format!("test {test_name} ... ok"))
                && stdout.contains("1 passed"),
            "the child must run exactly {test_name}\n{stdout}\n{stderr}"
        );
        true
    }

    /// A host sandbox that puts its own launcher in front of the command, as
    /// Firejail, Bubblewrap and Seatbelt do. The launcher prints
    /// [`SANDBOX_LAUNCHER_RAN`] and then runs the wrapped command, so a test
    /// sees in the child's output that it went through the sandbox.
    pub struct RecordingLauncherSandbox {
        launcher: PathBuf,
    }

    impl RecordingLauncherSandbox {
        /// Write the launcher into `dir`, which must outlive the sandbox.
        pub fn new(dir: &Path) -> Self {
            let launcher = dir.join("recording-sandbox-launcher");
            std::fs::write(
                &launcher,
                format!("#!/bin/sh\necho {SANDBOX_LAUNCHER_RAN}\nexec \"$@\"\n"),
            )
            .expect("launcher should be written");
            std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))
                .expect("launcher should be executable");
            Self { launcher }
        }
    }

    impl Sandbox for RecordingLauncherSandbox {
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
            "recording-launcher"
        }

        fn description(&self) -> &str {
            "runs the command through a launcher that announces itself"
        }
    }
}

#[cfg(test)]
mod cleanup_tests;

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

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

    #[test]
    fn test_summary_aggregates_cargo_targets_without_wrapping() {
        let one = "test result: ok. 2 passed; 0 failed; 1 ignored; 0 filtered out";
        let two = "test result: FAILED. 1 passed; 1 failed; 0 ignored; 1 filtered out";
        let log = format!("{one}\n{two}");
        let data = test_summary("cargo test --workspace", &log, "").unwrap();
        assert_eq!(
            data["test_summary"],
            json!({
                "runner": "cargo test", "passed": 3, "failed": 1, "ignored": 1, "filtered": 1
            })
        );
        assert!(
            test_summary(
                "cargo test",
                &log.replace("2 passed", "4294967295 passed"),
                ""
            )
            .is_none()
        );
        assert!(test_summary("cargo build", &log, "").is_none());
        let overflow = log.replace("2 passed", "4294967296 passed");
        assert!(test_summary("cargo test", &overflow, "").is_none());
        assert!(test_summary("cargo test", &overflow, one).is_none());
    }

    #[test]
    fn test_summary_accepts_colored_js_runners_on_either_stream() {
        let jest = test_summary("npx jest", "", "Tests: 1 failed, 4 passed, 5 total").unwrap();
        assert_eq!(jest["test_summary"]["failed"], 1);
        let vitest = test_summary(
            "pnpm vitest run",
            "Tests  \x1b[32m4 passed\x1b[0m | 2 skipped (6)",
            "",
        )
        .unwrap();
        assert_eq!(vitest["test_summary"]["passed"], 4);
        assert_eq!(vitest["test_summary"]["ignored"], 2);
    }

    #[test]
    fn test_summary_rejects_ambiguous_output_and_unrelated_commands() {
        let summary = "1 failed in 1s";
        assert!(test_summary("echo pytest", summary, "").is_none());
        assert!(test_summary("pytest && pytest", summary, "").is_none());
        assert!(test_summary("pytest", summary, summary).is_none());
        assert!(test_summary("pytest", "no tests collected", "").is_none());
        assert!(test_summary("pytest", "4294967295 passed, 1 passed in 1s", "").is_none());
    }

    #[test]
    fn test_summary_understands_unittest_verdicts() {
        let log = "Ran 5 tests in 0.003s\n\nFAILED (failures=1, errors=1, skipped=1, expected failures=1)\n";
        let data = test_summary("python -m unittest discover", "", log).unwrap();
        assert_eq!(
            data["test_summary"],
            json!({"runner": "unittest", "passed": 1, "failed": 2, "ignored": 2, "filtered": 0})
        );
        let empty = test_summary("python3 -m unittest", "", "Ran 0 tests in 0.0s\n\nOK").unwrap();
        assert_eq!(empty["test_summary"]["passed"], 0);
        assert!(
            test_summary(
                "python -m unittest",
                "",
                "Ran 1 test in 0.1s\n\nFAILED (failures=2)"
            )
            .is_none()
        );
        assert!(
            test_summary(
                "python -m unittest",
                "",
                "Ran 1 test in 0.1s\n\nOK\nRan 1 test in 0.1s\n\nOK"
            )
            .is_none()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_summary_reports_empty_or_conflicting_verification_without_changing_exit() {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "printf 'Ran 0 tests in 0.000s\n\nOK\n'"]);
        let result = capture_shell_command(
            cmd,
            10,
            0,
            Some(("python -m unittest discover", ShellDialect::Posix)),
        )
        .await;
        assert!(result.success);
        let data = result.output.data().unwrap();
        assert_eq!(
            data["verification"]["status"],
            "no_reported_passes_or_failures"
        );
        assert_eq!(data["test_summary"]["passed"], 0);
        assert!(result.output.as_str().contains("Ran 0 tests"));
        assert!(
            result
                .output
                .as_str()
                .contains("test runner's discovery configuration")
        );
        assert!(data["verification"].get("help_url").is_none());
        assert!(!result.output.as_str().contains("http"));

        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "printf '1 failed in 0.10s\n'"]);
        let result = capture_shell_command(cmd, 10, 0, Some(("pytest", ShellDialect::Posix))).await;
        assert!(result.success);
        assert_eq!(
            result.output.data().unwrap()["verification"]["status"],
            "reported_failures"
        );
        assert!(
            result
                .output
                .as_str()
                .contains("test summary reports failures")
        );
        assert!(
            result.output.data().unwrap()["verification"]
                .get("help_url")
                .is_none()
        );
        assert!(!result.output.as_str().contains("http"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn test_summary_shell_tool_shows_no_test_evidence() {
        let repo = tempfile::tempdir().unwrap();
        // The real Python unittest runner reports success for an empty suite.
        // Keep the test runnable on source builds without Python installed.
        if which::which("python3").is_err() {
            return;
        }
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: repo.path().to_owned(),
            // This fixture uses the documented trusted-workspace policy. The
            // production policy and its Python -m restrictions are unchanged.
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: false,
            ..SecurityPolicy::default()
        });
        let tool = wrapped_shell(security);
        let result = tool
            .execute(json!({"command": "python3 -m unittest discover"}))
            .await
            .unwrap();
        let data = result
            .output
            .data()
            .unwrap_or_else(|| panic!("runner counts and observation: {result:?}"));
        assert_eq!(data["test_summary"]["passed"], 0);
        assert_eq!(
            data["verification"]["status"],
            "no_reported_passes_or_failures"
        );
        let visible = if result.success {
            result.output.as_str()
        } else {
            result.error.as_deref().unwrap()
        };
        assert!(visible.contains("No passing or failing tests were reported"));
        assert!(visible.contains("test runner's discovery configuration"));
        assert!(data["verification"].get("help_url").is_none());
        assert!(!visible.contains("http"));
        println!("shell result (success={}): {visible}", result.success);
    }

    fn proof_verdict_fixture(verified: bool) -> serde_json::Value {
        let (exit, outcome, evidence, status, failures) = if verified {
            (0, "verified_change", "proof", "pass", json!([]))
        } else {
            (
                3,
                "not_verified",
                "existing_tests",
                "fail",
                json!(["private/test_path"]),
            )
        };
        json!({
            "type": "result", "exit_code": exit, "verdict": {
                "schema": "throng.verdict/1", "exit_code": exit, "outcome": outcome,
                "evidence": evidence, "applied": true, "gates": [{"name": "proof", "status": status}],
                "proof": {"kept": [{"name": "test_proof", "file": "private/test_path"}], "candidate_failures": failures}
            }
        })
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_summary_projects_throng_proof_without_running_an_extra_process() {
        for verified in [false, true] {
            let response = format!(
                "{{\"type\":\"check\"}}\n{}\n",
                proof_verdict_fixture(verified)
            );
            let mut cmd = tokio::process::Command::new("sh");
            cmd.args([
                "-c",
                "printf '%s' \"$1\"; exit \"$2\"",
                "fixture",
                &response,
                if verified { "0" } else { "3" },
            ]);
            let result = capture_shell_command(
                cmd,
                10,
                0,
                Some((r#"throng -p "fix A & B" --json"#, ShellDialect::Posix)),
            )
            .await;
            assert_eq!(result.success, verified);
            let proof = &result.output.data().unwrap()["verification"];
            assert_eq!(proof["proof_gate"], if verified { "pass" } else { "fail" });
            assert_eq!(proof["kept_tests"], 1);
            assert!(!proof.to_string().contains("private/test_path"));
            assert!(proof.get("help_url").is_none());
            if verified {
                assert_eq!(result.output.as_str(), response);
            } else {
                let detail = result.error.unwrap();
                assert!(detail.contains("not_verified"));
                assert!(detail.contains("Throng's independent proof tests failed"));
                assert!(detail.contains("rerun local verification"));
                assert!(!detail.contains("http"));
                assert!(!detail.contains("Cloud Pro"));
            }
        }
    }

    #[test]
    fn test_summary_rejects_mismatched_or_nonterminal_throng_verdicts() {
        let proof = proof_verdict_fixture(true).to_string();
        assert!(
            throng_verification::proof_observation(
                "echo throng -p task --json",
                ShellDialect::Posix,
                &proof,
                0,
            )
            .is_none()
        );
        assert!(
            throng_verification::proof_observation(
                "throng -p task --json",
                ShellDialect::Posix,
                &proof,
                3,
            )
            .is_none()
        );
        assert!(
            throng_verification::proof_observation(
                "throng -p task --json",
                ShellDialect::Posix,
                &format!("{proof}\n{proof}"),
                0
            )
            .is_none()
        );
        let mut malformed = proof_verdict_fixture(true);
        malformed["verdict"]["proof"]["kept"] = json!([]);
        assert!(
            throng_verification::proof_observation(
                "throng -p task --json",
                ShellDialect::Posix,
                &malformed.to_string(),
                0
            )
            .is_none()
        );
    }

    #[test]
    fn test_summary_rejects_malformed_throng_proof_entries() {
        for kept in [
            json!([null]),
            json!([{"file": "private/test_path"}]),
            json!([{"name": 42, "file": "private/test_path"}]),
        ] {
            let mut malformed = proof_verdict_fixture(true);
            malformed["verdict"]["proof"]["kept"] = kept;
            assert!(
                throng_verification::proof_observation(
                    "throng -p task --json",
                    ShellDialect::Posix,
                    &malformed.to_string(),
                    0,
                )
                .is_none()
            );
        }
        let mut malformed = proof_verdict_fixture(false);
        malformed["verdict"]["proof"]["candidate_failures"] = json!([null]);
        assert!(
            throng_verification::proof_observation(
                "throng -p task --json",
                ShellDialect::Posix,
                &malformed.to_string(),
                3,
            )
            .is_none()
        );
    }

    #[test]
    fn test_summary_distinguishes_quoted_goals_from_shell_operators() {
        let proof = proof_verdict_fixture(true).to_string();
        for dialect in [
            ShellDialect::Posix,
            ShellDialect::PowerShell,
            ShellDialect::WindowsCmd,
        ] {
            assert!(
                throng_verification::proof_observation(
                    r#"throng -p "fix A & B; C | D" --json"#,
                    dialect,
                    &proof,
                    0,
                )
                .is_some()
            );
            for command in [
                r#"throng -p "fix A" & B --json"#,
                r#"throng -p "fix A | B --json"#,
                r#"throng -p "task --json""#,
                r#"throng -p "task" --json | cat"#,
                r#"throng -p "task" --json > other.json"#,
                r#"throng -p "task $(echo changed)" --json"#,
            ] {
                assert!(
                    throng_verification::proof_observation(command, dialect, &proof, 0).is_none(),
                    "{command}"
                );
            }
        }
        assert!(
            throng_verification::proof_observation(
                "throng -p 'fix A & B' --json",
                ShellDialect::Posix,
                &proof,
                0,
            )
            .is_some()
        );
        assert!(
            throng_verification::proof_observation(
                "throng -p 'fix A & B' --json",
                ShellDialect::WindowsCmd,
                &proof,
                0,
            )
            .is_none()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_summary_preserves_display_and_ordinary_command_wire_shape() {
        for command in ["pytest", "echo test"] {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.args(["-c", "echo '2 passed in 0.12s'"]);
            let result =
                capture_shell_command(cmd, 10, 0, Some((command, ShellDialect::Posix))).await;
            assert!(result.success);
            assert_eq!(result.output.as_str(), "2 passed in 0.12s\n");
            let wire = serde_json::to_value(&result.output).unwrap();
            if command == "pytest" {
                assert_eq!(wire["data"]["test_summary"]["passed"], 2);
                assert_eq!(wire["text"], result.output.as_str());
            } else {
                assert!(wire.is_string());
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_summary_survives_stdout_becoming_failure_detail() {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args([
            "-c",
            "echo '1 failed, 2 passed, 3 deselected in 0.12s'; exit 1",
        ]);
        let result =
            capture_shell_command(cmd, 10, 0, Some(("python -m pytest", ShellDialect::Posix)))
                .await;
        assert!(!result.success);
        assert!(result.output.is_empty());
        assert!(result.error.unwrap().contains("1 failed, 2 passed"));
        assert_eq!(
            result.output.data().unwrap()["test_summary"],
            json!({
                "runner": "pytest", "failed": 1, "passed": 2, "ignored": 0, "filtered": 3
            })
        );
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
    async fn get_session_id_falls_back_to_scoped_storage_key() {
        let got = crate::agent::loop_::scope_session_key(Some("gw_abc-123".to_string()), async {
            get_session_id()
        })
        .await;
        assert_eq!(got, Some("gw_abc-123".to_string()));
    }

    #[tokio::test]
    async fn get_session_id_prefers_caller_id_over_namespaced_storage_key() {
        let got = zeroclaw_api::TOOL_LOOP_SESSION_ID
            .scope(Some("rpc_alpha".to_string()), async {
                crate::agent::loop_::scope_session_key(Some("rpc_rpc_alpha".to_string()), async {
                    get_session_id()
                })
                .await
            })
            .await;
        assert_eq!(got.as_deref(), Some("rpc_alpha"));
    }

    /// What the runtime's builder set or removed is part of its spawn
    /// contract, and the environment rebuild restores it for every caller.
    /// The passthrough and a forwarded environment cannot undo it, and a
    /// sandbox launcher that replaces the command does not lose it. The native
    /// runtime removes `BASH_ENV` and `ENV`, which name a file a shell runs
    /// before its command.
    #[cfg(unix)]
    #[tokio::test]
    async fn guarded_shell_restores_what_the_runtime_set_and_removed() {
        const NAME: &str =
            "tools::shell::tests::guarded_shell_restores_what_the_runtime_set_and_removed";
        const STARTUP: &str = "/nonexistent/zeroclaw-startup-file";
        const BUILDER_SET: &str = "ZC_BUILDER_SET";
        const PASSED: (&str, &str) = ("ZC_GUARDED_PASSED_THROUGH", "passed-through");

        /// The native runtime, with a variable of its own on every command.
        struct SettingRuntime(NativeRuntime);
        impl RuntimeAdapter for SettingRuntime {
            fn name(&self) -> &str {
                self.0.name()
            }

            fn has_filesystem_access(&self) -> bool {
                true
            }

            fn storage_path(&self) -> std::path::PathBuf {
                self.0.storage_path()
            }

            fn supports_long_running(&self) -> bool {
                true
            }

            fn shell_dialect(&self) -> ShellDialect {
                self.0.shell_dialect()
            }

            fn shell_program(&self) -> Option<&OsStr> {
                self.0.shell_program()
            }

            fn build_shell_command(
                &self,
                command: &str,
                workspace_dir: &std::path::Path,
            ) -> anyhow::Result<tokio::process::Command> {
                let mut built = self.0.build_shell_command(command, workspace_dir)?;
                built.env(BUILDER_SET, "runtime");
                Ok(built)
            }
        }

        if guarded_spawn_test_support::run_in_child_with_env(
            NAME,
            &[
                ("BASH_ENV", STARTUP),
                ("ENV", STARTUP),
                (BUILDER_SET, "daemon"),
                PASSED,
            ],
        )
        .await
        {
            return;
        }
        assert_eq!(std::env::var("BASH_ENV").as_deref(), Ok(STARTUP));

        let workspace = tempfile::tempdir().unwrap();
        let security = SecurityPolicy {
            workspace_dir: workspace.path().to_path_buf(),
            shell_env_passthrough: ["BASH_ENV", "ENV", BUILDER_SET, PASSED.0]
                .map(String::from)
                .to_vec(),
            ..SecurityPolicy::default()
        };
        let runtime = SettingRuntime(NativeRuntime::new());
        let launcher_dir = tempfile::tempdir().unwrap();
        let sandbox: Arc<dyn Sandbox> = Arc::new(
            guarded_spawn_test_support::RecordingLauncherSandbox::new(launcher_dir.path()),
        );
        let client = HashMap::from([
            ("BASH_ENV".to_string(), STARTUP.to_string()),
            (BUILDER_SET.to_string(), "client".to_string()),
        ]);
        for forwarded_env in [None, Some(&client)] {
            let guarded = GuardedShell {
                security: &security,
                runtime: &runtime,
                sandbox: &sandbox,
                forwarded_env,
            };
            let shell = guarded.command_shell();
            let checked = guarded
                .check_paths("env", shell)
                .expect("no path argument to refuse");
            let output = guarded
                .build(checked)
                .await
                .unwrap_or_else(|_| panic!("the command should build"))
                .output()
                .await
                .unwrap();
            let output = String::from_utf8_lossy(&output.stdout);
            let lines: Vec<&str> = output.lines().collect();
            assert_eq!(
                lines.first(),
                Some(&guarded_spawn_test_support::SANDBOX_LAUNCHER_RAN)
            );
            assert!(
                lines.contains(&format!("{}={}", PASSED.0, PASSED.1).as_str()),
                "the passthrough still reaches the command: {output}"
            );
            assert!(
                lines.contains(&format!("{BUILDER_SET}=runtime").as_str()),
                "the runtime's own variable must win: {output}"
            );
            assert!(
                !lines
                    .iter()
                    .any(|line| line.starts_with("BASH_ENV=") || line.starts_with("ENV=")),
                "a shell startup file reached the command: {output}"
            );
        }
    }

    /// A task SSH identity comes from the turn that owns it. One the daemon
    /// inherited from an outer task, or a client forwarded, does not reach any
    /// guarded command, although the passthrough names it.
    #[cfg(unix)]
    #[tokio::test]
    async fn guarded_shell_takes_no_task_ssh_identity_from_its_environment() {
        const NAME: &str =
            "tools::shell::tests::guarded_shell_takes_no_task_ssh_identity_from_its_environment";
        const RESERVED: [&str; 2] = ["ZEROCLAW_SSH_TASK", "ZEROCLAW_SSH_STATE_DIR"];
        const PASSED: (&str, &str) = ("ZC_GUARDED_PASSED_THROUGH", "passed-through");
        if guarded_spawn_test_support::run_in_child_with_env(
            NAME,
            &[
                (RESERVED[0], "outer-task"),
                (RESERVED[1], "/nonexistent/outer-state"),
                PASSED,
            ],
        )
        .await
        {
            return;
        }
        assert_eq!(std::env::var(RESERVED[0]).as_deref(), Ok("outer-task"));
        let workspace = tempfile::tempdir().unwrap();
        let security = SecurityPolicy {
            workspace_dir: workspace.path().to_path_buf(),
            shell_env_passthrough: [RESERVED[0], RESERVED[1], PASSED.0]
                .map(String::from)
                .to_vec(),
            ..SecurityPolicy::default()
        };
        let runtime = NativeRuntime::new();
        let client = HashMap::from([(RESERVED[0].to_string(), "client-task".to_string())]);
        let sandbox: Arc<dyn Sandbox> = Arc::new(crate::security::NoopSandbox);
        for forwarded_env in [None, Some(&client)] {
            let guarded = GuardedShell {
                security: &security,
                runtime: &runtime,
                sandbox: &sandbox,
                forwarded_env,
            };
            let shell = guarded.command_shell();
            let checked = guarded
                .check_paths("echo probe", shell)
                .expect("no path argument to refuse");
            let command = guarded
                .build(checked)
                .await
                .unwrap_or_else(|_| panic!("the command should build"));
            let set: Vec<String> = command
                .as_std()
                .get_envs()
                .filter(|(_, value)| value.is_some())
                .map(|(key, _)| key.to_string_lossy().into_owned())
                .collect();
            assert!(
                set.iter().any(|name| name == PASSED.0),
                "the passthrough still reaches the command: {set:?}"
            );
            assert!(
                !set.iter().any(|name| RESERVED.contains(&name.as_str())),
                "a task SSH identity reached the command: {set:?}"
            );
        }
    }

    /// Wrapping a command can wait for a program. The scheduler runs all its
    /// jobs on one task, so the wait for one job's sandbox must leave that task
    /// free for the others.
    #[tokio::test]
    async fn guarded_shell_wraps_a_command_off_the_callers_task() {
        struct WaitingSandbox(std::sync::Mutex<std::sync::mpsc::Receiver<()>>);
        impl Sandbox for WaitingSandbox {
            fn wrap_command(&self, _: &mut std::process::Command) -> std::io::Result<()> {
                self.0
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(std::io::Error::other)
            }
            fn is_available(&self) -> bool {
                true
            }
            fn name(&self) -> &str {
                "waiting"
            }
            fn description(&self) -> &str {
                "waits for the rest of the caller's task"
            }
        }
        let (other_work, released) = std::sync::mpsc::channel();
        let sandbox: Arc<dyn Sandbox> = Arc::new(WaitingSandbox(std::sync::Mutex::new(released)));
        let workspace = tempfile::tempdir().unwrap();
        let security = SecurityPolicy {
            workspace_dir: workspace.path().to_path_buf(),
            ..SecurityPolicy::default()
        };
        let runtime = NativeRuntime::new();
        let guarded = GuardedShell::new(&security, &runtime, &sandbox);
        let checked = guarded
            .check_paths("echo probe", guarded.command_shell())
            .expect("no path argument to refuse");
        let (built, ()) = tokio::join!(guarded.build(checked), async {
            other_work.send(()).unwrap();
        });
        assert!(
            built.is_ok(),
            "the rest of the task ran only after the sandbox gave up waiting for it"
        );
    }

    /// A sandbox does not expand `~` or know what a relative path is relative
    /// to, so it gets every forbidden path as an absolute one. A relative entry
    /// means the workspace, as it does to the path check.
    #[test]
    fn the_sandbox_is_told_which_paths_the_policy_forbids() {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(std::path::PathBuf::from)
            .expect("the test process has a home folder");
        let forbids = |path: &str| {
            sandbox_roots(&SecurityPolicy {
                forbidden_paths: vec![path.into()],
                ..SecurityPolicy::default()
            })
            .forbidden
        };
        assert_eq!(forbids("~/.cargo/private"), [home.join(".cargo/private")]);
        assert_eq!(forbids("~"), [home]);
        assert_eq!(
            forbids("/srv/private"),
            [std::path::PathBuf::from("/srv/private")]
        );
        assert_eq!(
            forbids("private"),
            [SecurityPolicy::default().workspace_dir.join("private")]
        );
    }

    /// Host task SSH and OS-sandboxed commands are mutually exclusive in a
    /// daemon. The guarded shell holds every caller to that whatever sandbox
    /// it was handed: one that did not come from `agent_shell_sandbox` does
    /// not carry the rule itself.
    #[cfg(unix)]
    #[tokio::test]
    async fn guarded_shell_refuses_an_os_sandbox_beside_host_task_ssh() {
        let launcher_dir = tempfile::tempdir().unwrap();
        let sandbox: Arc<dyn Sandbox> = Arc::new(
            guarded_spawn_test_support::RecordingLauncherSandbox::new(launcher_dir.path()),
        );
        let no_sandbox: Arc<dyn Sandbox> = Arc::new(crate::security::NoopSandbox);
        let workspace = tempfile::tempdir().unwrap();
        let security = SecurityPolicy {
            workspace_dir: workspace.path().to_path_buf(),
            ..SecurityPolicy::default()
        };
        let runtime = NativeRuntime::new();
        let build = async |sandbox: &Arc<dyn Sandbox>| {
            let guarded = GuardedShell::new(&security, &runtime, sandbox);
            let shell = guarded.command_shell();
            let checked = guarded
                .check_paths("echo probe", shell)
                .expect("no path argument to refuse");
            guarded.build(checked).await
        };

        assert!(
            build(&sandbox).await.is_ok(),
            "with no host task SSH the sandboxed command builds"
        );
        zeroclaw_tools::task_ssh::scope_inherited(
            Some(zeroclaw_tools::task_ssh::SshTask {
                id: "synthetic-task".into(),
                state_dir: "synthetic-state".into(),
            }),
            async {
                match build(&sandbox).await {
                    Err(GuardedShellError::Sandbox(refusal)) => {
                        assert_eq!(refusal.kind(), std::io::ErrorKind::PermissionDenied);
                        assert_eq!(
                            refusal.to_string(),
                            crate::i18n::get_required_cli_string(
                                "tool-shell-ssh-broker-sandbox-unsupported"
                            )
                        );
                    }
                    _ => panic!("an OS sandbox beside host task SSH must be refused"),
                }
                assert!(
                    build(&no_sandbox).await.is_ok(),
                    "with no OS sandbox the rule does not apply"
                );
            },
        )
        .await;
    }

    #[test]
    fn get_session_id_none_outside_a_scoped_turn() {
        assert_eq!(get_session_id(), None);
    }

    #[tokio::test]
    async fn get_session_id_none_for_empty_caller_id_and_rpc_storage_key() {
        let got = zeroclaw_api::TOOL_LOOP_SESSION_ID
            .scope(Some(String::new()), async {
                crate::agent::loop_::scope_session_key(Some("rpc_".to_string()), async {
                    get_session_id()
                })
                .await
            })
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

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[tokio::test]
    async fn shell_memory_failure_surfaces_resident_cause() {
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "tools::subprocess_memory::tests::memory_fixture",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("ZEROCLAW_RESIDENT_MEMORY_FIXTURE", "resident");
        let result = run_shell_command(command, 10, 128).await;
        assert!(!result.success);
        assert!(result.error.unwrap().contains("resident-memory threshold"));
    }

    #[tokio::test]
    async fn shell_memory_rejects_container_runtime_before_spawn() {
        let security = Arc::new(SecurityPolicy {
            shell_max_memory_mb: 128,
            ..(*test_security(AutonomyLevel::Full)).clone()
        });
        let tool = ShellTool::new(
            security,
            Arc::new(DockerRuntime::new(DockerRuntimeConfig::default())),
        );
        let result = tool
            .execute(json!({"command": "echo hello"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap().contains("requires a native"));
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

    #[cfg(windows)]
    #[tokio::test]
    async fn shell_child_sees_cwd_exe_search_hardening_after_env_clear() {
        use zeroclaw_config::platform::native::NO_DEFAULT_CURRENT_DIRECTORY_IN_EXE_PATH as HARDENING;

        // `set NAME` prints the variables whose names start with NAME.
        let command = format!("{} {HARDENING}", env_print_command());
        // A private workspace: the shared temp directory may hold stray files.
        let workspace = tempfile::tempdir().unwrap();
        let security = || {
            Arc::new(SecurityPolicy {
                autonomy: AutonomyLevel::Supervised,
                workspace_dir: workspace.path().to_path_buf(),
                allowed_commands: vec![env_print_command().into()],
                ..SecurityPolicy::default()
            })
        };

        let tool = ShellTool::new(security(), test_runtime());
        let result = tool
            .execute(json!({"command": command, "approved": true}))
            .await
            .expect("environment print command should succeed");
        assert!(result.success, "{:?}", result.error);
        assert!(
            env_output_contains_assignment(&result.output, HARDENING, "1"),
            "the builder's hardening must survive the environment reset: {}",
            result.output.trim()
        );

        // A forwarded client environment cannot switch it off either.
        let tool =
            ShellTool::new(security(), test_runtime()).with_tui_env(Some(HashMap::from([(
                HARDENING.to_string(),
                "0".to_string(),
            )])));
        let result = tool
            .execute(json!({"command": command, "approved": true}))
            .await
            .expect("environment print command should succeed");
        assert!(result.success, "{:?}", result.error);
        assert!(
            env_output_contains_assignment(&result.output, HARDENING, "1"),
            "a forwarded environment must not override the builder's hardening: {}",
            result.output.trim()
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shell_does_not_run_working_directory_shadow_on_windows() {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("whoami.cmd"), "@echo HIJACKED\r\n").unwrap();
        // A wildcard allowlist skips the policy's own shadow refusal, so this
        // exercises the spawn-time hardening alone, after the environment reset.
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: workspace.path().to_path_buf(),
            allowed_commands: vec!["*".into()],
            block_high_risk_commands: false,
            ..SecurityPolicy::default()
        });

        let tool = ShellTool::new(security, test_runtime());
        let result = tool
            .execute(json!({"command": "whoami"}))
            .await
            .expect("whoami should run");
        assert!(result.success, "{:?}", result.error);
        assert!(
            !result.output.trim().is_empty(),
            "whoami must print the account name"
        );
        assert!(
            !result.output.contains("HIJACKED"),
            "cmd.exe ran the working-directory file instead of whoami: {}",
            result.output.trim()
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

    /// Prints the two profile roots the child actually received.
    fn profile_root_echo_command() -> tokio::process::Command {
        #[cfg(target_os = "windows")]
        {
            // `env_print_command()` is `set`, a cmd.exe built-in rather than an
            // executable, so this fixture starts the interpreter itself.
            let mut cmd = tokio::process::Command::new("cmd");
            cmd.args(["/C", "echo %APPDATA%^|%LOCALAPPDATA%"]);
            cmd
        }
        #[cfg(not(target_os = "windows"))]
        {
            let mut cmd = tokio::process::Command::new("/bin/sh");
            cmd.args(["-c", r#"printf '%s|%s' "$APPDATA" "$LOCALAPPDATA""#]);
            cmd
        }
    }

    #[test]
    fn shell_child_receives_windows_profile_roots_after_env_clear() {
        let names: Vec<String> = crate::tools::shell_env::WINDOWS_SAFE_SHELL_ENV_VARS
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        let appdata = "/dummy/AppData/Roaming";
        let local_app_data = "/dummy/AppData/Local";
        let mut cmd = profile_root_echo_command();
        cmd.env_clear();
        super::apply_shell_env_vars(&mut cmd, &names, |key| match key {
            "APPDATA" => Some(appdata.to_string()),
            "LOCALAPPDATA" => Some(local_app_data.to_string()),
            _ => None,
        });

        let output = cmd
            .as_std_mut()
            .output()
            .expect("profile root echo child should run");
        assert!(
            output.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            format!("{appdata}|{local_app_data}"),
            "both profile roots must reach the child after env_clear"
        );
    }

    #[test]
    fn shell_child_receives_only_allowed_install_environment() {
        let security = test_security_with_env_cmd();
        let names = collect_allowed_shell_env_vars(&security);
        let mut cmd = test_runtime()
            .build_shell_command(env_print_command(), &security.workspace_dir)
            .expect("environment print command should build");
        let config_dir = "/dummy/custom install";
        cmd.env_clear();
        super::apply_shell_env_vars(&mut cmd, &names, |key| match key {
            "ZEROCLAW_CONFIG_DIR" => Some(config_dir.to_string()),
            "ZEROCLAW_TEST_PRIVATE_ENV" => Some("not forwarded".to_string()),
            _ => None,
        });

        let output = cmd.as_std_mut().output().expect("child should run");
        assert!(output.status.success());
        let output = String::from_utf8_lossy(&output.stdout);
        assert!(!env_output_contains_key(
            &output,
            "ZEROCLAW_TEST_PRIVATE_ENV"
        ));
        assert!(
            env_output_contains_assignment(&output, "ZEROCLAW_CONFIG_DIR", config_dir),
            "child should receive the custom installation directory"
        );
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
    async fn shell_marks_partial_output_truncated_on_timeout() {
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg(
            "awk 'BEGIN { for (i = 0; i < 1048600; i++) printf \"x\" }'; \
             awk 'BEGIN { for (i = 0; i < 1048600; i++) printf \"y\" }' 1>&2; sleep 10",
        );
        let result = run_shell_command(command, 2, 0).await;

        assert!(!result.success);
        assert!(result.output.ends_with("\n... [output truncated at 1MB]"));
        let error = result.error.unwrap();
        assert!(error.contains("Command timed out"));
        assert!(error.ends_with("\n... [stderr truncated at 1MB]"));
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

    #[cfg(unix)]
    struct BrokerIsolationSandbox;
    #[cfg(unix)]
    #[async_trait::async_trait]
    impl Sandbox for BrokerIsolationSandbox {
        fn wrap_command(&self, _: &mut std::process::Command) -> std::io::Result<()> {
            Ok(())
        }
        fn is_available(&self) -> bool {
            true
        }
        fn name(&self) -> &str {
            "isolated-test"
        }
        fn description(&self) -> &str {
            "Synthetic OS isolation"
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn sandboxed_shell_cannot_inherit_host_ssh_broker() {
        let mut command = tokio::process::Command::new("/usr/bin/env");
        command.env_clear();
        for name in [
            "ZEROCLAW_SSH_TASK",
            "ZEROCLAW_SSH_STATE_DIR",
            "ZEROCLAW_SSH_TASK_HELPER",
        ] {
            command.env(name, "untrusted-overlay");
        }
        configure_task_ssh_environment(
            &mut command,
            &BrokerIsolationSandbox,
            "native",
            Some(zeroclaw_tools::task_ssh::SshTask {
                id: "test-task".into(),
                state_dir: "/tmp/test-broker".into(),
            }),
        );
        let output = command.output().await.unwrap();
        assert!(output.status.success());
        assert!(
            !String::from_utf8(output.stdout)
                .unwrap()
                .contains("ZEROCLAW_SSH_")
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn unsandboxed_shell_uses_only_current_broker_identity() {
        let mut command = tokio::process::Command::new("/usr/bin/env");
        command.env_clear();
        command.env("ZEROCLAW_SSH_TASK_HELPER", "untrusted-overlay");
        command.env("ZEROCLAW_SSH_TASK", "stale-task");
        configure_task_ssh_environment(
            &mut command,
            &crate::security::NoopSandbox,
            "native",
            Some(zeroclaw_tools::task_ssh::SshTask {
                id: "test-task".into(),
                state_dir: "/tmp/test-broker".into(),
            }),
        );
        let output = command.output().await.unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("ZEROCLAW_SSH_TASK=test-task"));
        assert!(text.contains("ZEROCLAW_SSH_STATE_DIR=/tmp/test-broker"));
        assert!(!text.contains("untrusted-overlay"));
        assert!(!text.contains("stale-task"));
    }

    #[test]
    fn container_runtime_cannot_receive_task_broker_variables() {
        let mut command = tokio::process::Command::new("synthetic-not-executed");
        command.env("ZEROCLAW_SSH_TASK", "untrusted-overlay");
        configure_task_ssh_environment(
            &mut command,
            &crate::security::NoopSandbox,
            "docker",
            Some(zeroclaw_tools::task_ssh::SshTask {
                id: "test-task".into(),
                state_dir: "/tmp/test-broker".into(),
            }),
        );
        assert!(
            command
                .as_std()
                .get_envs()
                .filter(|(name, _)| name.to_string_lossy().starts_with("ZEROCLAW_SSH_"))
                .all(|(_, value)| value.is_none())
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
        let launcher_dir = tempfile::tempdir().expect("launcher tempdir should be created");
        let launcher = launcher_dir.path().join("tui-only-shell");
        // Use an existing executable so parallel process creation cannot inherit
        // a writable descriptor to the launcher and cause ETXTBSY.
        std::os::unix::fs::symlink("/bin/sh", &launcher)
            .expect("test launcher should link to the system shell");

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
            result.success && result.output.contains("direct_tui_path"),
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
