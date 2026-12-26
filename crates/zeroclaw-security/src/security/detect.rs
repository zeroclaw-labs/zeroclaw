//! Auto-detection of available security features

use crate::security::policy::SandboxPolicy;
use crate::security::traits::Sandbox;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zeroclaw_config::schema::{RuntimeKind, SandboxBackend, SandboxConfig};

/// Extra filesystem roots beyond the primary workspace that a sandbox should
/// also grant access to, mirroring `SecurityPolicy`'s allowed-roots tiers
/// (`allowed_roots`, `allowed_roots_read_only`, `allowed_roots_write_only`).
/// Backends that build per-path rulesets (Landlock and macOS Seatbelt)
/// consume this; others ignore it.
#[derive(Debug, Clone, Default)]
pub struct SandboxExtraRoots {
    pub read_write: Vec<PathBuf>,
    pub read_only: Vec<PathBuf>,
    pub write_only: Vec<PathBuf>,
    /// Absolute forbidden paths from `SecurityPolicy` (tilde already expanded).
    /// Seatbelt applies these as deny rules under the home-dotfile grant so a
    /// configured `~/.private-secrets` cannot ride an allowlisted toolchain
    /// dotfile such as `~/.cargo`.
    pub forbidden: Vec<PathBuf>,
}

const NOOP_DESCRIPTION: &str = "No sandboxing (application-layer security only)";
const LANDLOCK_DESCRIPTION: &str = "Linux kernel LSM sandboxing (filesystem access control)";
const FIREJAIL_DESCRIPTION: &str = "Linux user-space sandbox (requires firejail to be installed)";
const BUBBLEWRAP_DESCRIPTION: &str = "User namespace sandbox (requires bwrap)";
const DOCKER_DESCRIPTION: &str = "Docker container isolation (requires docker)";
const SEATBELT_DESCRIPTION: &str = "macOS Seatbelt sandbox (built-in sandbox-exec)";

/// Side-effect-light description of the sandbox backend the runtime would use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxPosture {
    pub requested_backend: &'static str,
    pub active_backend: &'static str,
    pub active_description: String,
    pub fallback: bool,
}

/// Inspect sandbox backend selection without returning a usable sandbox.
///
/// This does not enforce anything, but on Linux it is **not** a minimal or
/// side-effect-free probe: `landlock_available` reaches
/// `LandlockSandbox::with_roots`, which builds the full ruleset execution will
/// use — opening every configured path and emitting the same DEBUG/WARN
/// diagnostics for absent, unopenable, or unenforceable roots. That is
/// deliberate. Deciding availability from a cheaper probe is what let posture
/// report a backend as active while every subsequent spawn failed; validating
/// through the real construction keeps the two answers in step. The exception
/// is a launcher that was not heard: its backend is reported, and commands are
/// refused until it answers.
///
/// The ruleset is dropped without `restrict_self`, so the calling process is
/// never confined.
#[must_use]
pub fn sandbox_posture(
    sandbox: &SandboxConfig,
    runtime_kind: RuntimeKind,
    workspace_dir: Option<&Path>,
    extra_roots: &SandboxExtraRoots,
) -> SandboxPosture {
    let requested_backend = sandbox_backend_name(&sandbox.backend);
    if matches!(sandbox.backend, SandboxBackend::None) || sandbox.enabled == Some(false) {
        let active = runtime_fallback_backend(runtime_kind);
        return sandbox_posture_result(requested_backend, active.name(), active.description());
    }

    let (active_backend, _) =
        configured_backend_selection(&sandbox.backend, runtime_kind, workspace_dir, extra_roots);

    sandbox_posture_result(
        requested_backend,
        active_backend.name(),
        firejail_args_description(active_backend, &sandbox.firejail_args)
            .unwrap_or_else(|| active_backend.description()),
    )
}

/// When Firejail is the active backend and its configured `firejail_args`
/// would be rejected, the posture says so (and that commands are blocked)
/// rather than describing Firejail as if those arguments applied.
fn firejail_args_description(
    active_backend: SelectedSandboxBackend,
    firejail_args: &[String],
) -> Option<String> {
    if !matches!(active_backend, SelectedSandboxBackend::Firejail) {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        super::firejail::FirejailSandbox::validate_extra_args(firejail_args)
            .err()
            .map(|error| firejail_args_rejected_description(&error))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = firejail_args;
        None
    }
}

fn sandbox_posture_result(
    requested_backend: &'static str,
    active_backend: &'static str,
    active_description: String,
) -> SandboxPosture {
    SandboxPosture {
        requested_backend,
        active_backend,
        active_description,
        // An explicit `backend = "docker"` on the Docker runtime is honored by
        // the runtime container itself, so it is not a fallback.
        fallback: !matches!(requested_backend, "auto" | "none")
            && active_backend != requested_backend
            && !(requested_backend == "docker" && active_backend == "docker-runtime"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedSandboxBackend {
    None,
    Landlock,
    Firejail,
    Bubblewrap,
    Docker,
    /// No additional sandbox wrapper is constructed, but containment is not
    /// lost: `runtime.kind = "docker"` already runs every command inside the
    /// runtime container. Distinct from `None` so posture reporting does not
    /// describe this state as application-layer-only.
    DockerRuntime,
    SandboxExec,
}

impl SelectedSandboxBackend {
    fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Landlock => "landlock",
            Self::Firejail => "firejail",
            Self::Bubblewrap => "bubblewrap",
            Self::Docker => "docker",
            Self::DockerRuntime => "docker-runtime",
            Self::SandboxExec => "sandbox-exec",
        }
    }

    fn description(self) -> String {
        match self {
            Self::None => NOOP_DESCRIPTION.to_string(),
            Self::Landlock => LANDLOCK_DESCRIPTION.to_string(),
            Self::Firejail => FIREJAIL_DESCRIPTION.to_string(),
            Self::Bubblewrap => BUBBLEWRAP_DESCRIPTION.to_string(),
            Self::Docker => DOCKER_DESCRIPTION.to_string(),
            Self::DockerRuntime => zeroclaw_i18n::get_required_cli_string(
                "cli-security-status-sandbox-description-docker-runtime",
            ),
            Self::SandboxExec => SEATBELT_DESCRIPTION.to_string(),
        }
    }

    fn from_config(backend: &SandboxBackend) -> Option<Self> {
        match backend {
            SandboxBackend::Auto | SandboxBackend::None => None,
            SandboxBackend::Landlock => Some(Self::Landlock),
            SandboxBackend::Firejail => Some(Self::Firejail),
            SandboxBackend::Bubblewrap => Some(Self::Bubblewrap),
            SandboxBackend::Docker => Some(Self::Docker),
            SandboxBackend::SandboxExec => Some(Self::SandboxExec),
        }
    }
}

fn configured_backend_selection(
    backend: &SandboxBackend,
    runtime_kind: RuntimeKind,
    workspace_dir: Option<&Path>,
    extra_roots: &SandboxExtraRoots,
) -> (SelectedSandboxBackend, Option<String>) {
    let mut rejection = None;
    let selected = configured_backend_selection_with(backend, runtime_kind, |selected| {
        let (available, reason) = probe_requested_backend(selected, workspace_dir, extra_roots);
        if !available && rejection.is_none() {
            rejection = reason;
        }
        available
    });
    (selected, rejection)
}

fn configured_backend_selection_with(
    backend: &SandboxBackend,
    runtime_kind: RuntimeKind,
    mut is_available: impl FnMut(SelectedSandboxBackend) -> bool,
) -> SelectedSandboxBackend {
    if matches!(backend, SandboxBackend::Auto) {
        return detect_best_backend_with(runtime_kind, is_available);
    }

    if matches!(backend, SandboxBackend::Docker) && matches!(runtime_kind, RuntimeKind::Docker) {
        return SelectedSandboxBackend::DockerRuntime;
    }

    SelectedSandboxBackend::from_config(backend)
        .filter(|selected| sandbox_backend_compatible_with_runtime(*selected, runtime_kind))
        .filter(|selected| is_available(*selected))
        .unwrap_or_else(|| runtime_fallback_backend(runtime_kind))
}

fn runtime_fallback_backend(runtime_kind: RuntimeKind) -> SelectedSandboxBackend {
    if matches!(runtime_kind, RuntimeKind::Docker) {
        SelectedSandboxBackend::DockerRuntime
    } else {
        SelectedSandboxBackend::None
    }
}

fn sandbox_backend_compatible_with_runtime(
    selected: SelectedSandboxBackend,
    runtime_kind: RuntimeKind,
) -> bool {
    !(matches!(selected, SelectedSandboxBackend::Docker)
        && matches!(runtime_kind, RuntimeKind::Docker))
}

fn detect_best_backend(
    runtime_kind: RuntimeKind,
    workspace_dir: Option<&Path>,
    extra_roots: &SandboxExtraRoots,
) -> SelectedSandboxBackend {
    detect_best_backend_with(runtime_kind, |selected| {
        sandbox_backend_available(selected, workspace_dir, extra_roots)
    })
}

/// Auto-detection never selects the Docker sandbox backend: on the native
/// runtime it is opt-in, and on the Docker runtime the container is already
/// the boundary. Naming `docker` explicitly still selects it on native.
fn detect_best_backend_with(
    runtime_kind: RuntimeKind,
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos")),
        allow(unused_mut, unused_variables)
    )]
    mut is_available: impl FnMut(SelectedSandboxBackend) -> bool,
) -> SelectedSandboxBackend {
    #[cfg(target_os = "linux")]
    {
        #[cfg(feature = "sandbox-landlock")]
        {
            if is_available(SelectedSandboxBackend::Landlock) {
                return SelectedSandboxBackend::Landlock;
            }
        }

        if is_available(SelectedSandboxBackend::Firejail) {
            return SelectedSandboxBackend::Firejail;
        }
    }

    #[cfg(target_os = "macos")]
    {
        #[cfg(feature = "sandbox-bubblewrap")]
        {
            if is_available(SelectedSandboxBackend::Bubblewrap) {
                return SelectedSandboxBackend::Bubblewrap;
            }
        }

        if is_available(SelectedSandboxBackend::SandboxExec) {
            return SelectedSandboxBackend::SandboxExec;
        }
    }

    runtime_fallback_backend(runtime_kind)
}

/// Probe the explicitly requested backend and, when it refuses, return the
/// explanation it produced. Bubblewrap and Landlock can explain themselves;
/// the remaining backends keep the generic fallback warning. The reason comes
/// from the same probe that decided availability: re-probing on the failure
/// path would run the launcher a second time, without a timeout, and could
/// disagree with the first result.
fn probe_requested_backend(
    backend: SelectedSandboxBackend,
    workspace_dir: Option<&Path>,
    extra_roots: &SandboxExtraRoots,
) -> (bool, Option<String>) {
    match backend {
        SelectedSandboxBackend::Bubblewrap => return bubblewrap_availability(),
        SelectedSandboxBackend::Landlock => {
            return landlock_availability(workspace_dir, extra_roots);
        }
        _ => {}
    }
    (
        sandbox_backend_available(backend, workspace_dir, extra_roots),
        None,
    )
}

#[cfg(all(
    feature = "sandbox-bubblewrap",
    any(target_os = "linux", target_os = "macos")
))]
fn bubblewrap_availability() -> (bool, Option<String>) {
    let probe = super::bubblewrap::BubblewrapSandbox::probe();
    (
        can_be_selected(&probe),
        probe.err().map(|error| error.to_string()),
    )
}

#[cfg(not(all(
    feature = "sandbox-bubblewrap",
    any(target_os = "linux", target_os = "macos")
)))]
fn bubblewrap_availability() -> (bool, Option<String>) {
    (
        false,
        Some("the bubblewrap backend is not compiled for this build".to_string()),
    )
}

fn sandbox_backend_available(
    backend: SelectedSandboxBackend,
    workspace_dir: Option<&Path>,
    extra_roots: &SandboxExtraRoots,
) -> bool {
    match backend {
        SelectedSandboxBackend::None => true,
        // Containment comes from the runtime container itself; there is no
        // host-side wrapper to probe.
        SelectedSandboxBackend::DockerRuntime => true,
        SelectedSandboxBackend::Landlock => landlock_available(workspace_dir, extra_roots),
        SelectedSandboxBackend::Firejail => {
            #[cfg(target_os = "linux")]
            {
                can_be_selected(&super::firejail::FirejailSandbox::probe())
            }
            #[cfg(not(target_os = "linux"))]
            {
                false
            }
        }
        SelectedSandboxBackend::Bubblewrap => {
            #[cfg(feature = "sandbox-bubblewrap")]
            {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    can_be_selected(&super::bubblewrap::BubblewrapSandbox::probe())
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                {
                    false
                }
            }
            #[cfg(not(feature = "sandbox-bubblewrap"))]
            {
                false
            }
        }
        SelectedSandboxBackend::Docker => {
            let result = if let Some(ws) = workspace_dir {
                super::docker::DockerSandbox::with_workspace(
                    super::docker::DockerSandbox::default_image(),
                    ws.to_path_buf(),
                )
            } else {
                super::docker::DockerSandbox::probe()
            };
            can_be_selected(&result)
        }
        SelectedSandboxBackend::SandboxExec => seatbelt_available(),
    }
}

/// Whether a backend whose launcher was asked for its version can be selected.
/// One whose answer was not heard can: it may well work, and the fallback for a
/// backend that is not selected is no sandbox at all. What is then built for it
/// refuses commands, see [`SilentLauncherSandbox`].
fn can_be_selected<S>(probe: &std::io::Result<S>) -> bool {
    probe.as_ref().err().is_none_or(super::launcher::unheard)
}

#[cfg(target_os = "macos")]
fn seatbelt_available() -> bool {
    Path::new(super::seatbelt::SANDBOX_EXEC_PATH).is_file()
}

#[cfg(not(target_os = "macos"))]
fn seatbelt_available() -> bool {
    false
}

fn landlock_available(workspace_dir: Option<&Path>, extra_roots: &SandboxExtraRoots) -> bool {
    landlock_availability(workspace_dir, extra_roots).0
}

/// Landlock's refusal carries the kernel's own answer: the constructor builds
/// the ruleset execution depends on, and a kernel that will not enforce it
/// says so there. Dropping that message leaves an operator with a daemon that
/// fell back to no sandbox at all and no record of why.
#[cfg(all(feature = "sandbox-landlock", target_os = "linux"))]
fn landlock_availability(
    workspace_dir: Option<&Path>,
    extra_roots: &SandboxExtraRoots,
) -> (bool, Option<String>) {
    match super::landlock::LandlockSandbox::with_roots(
        workspace_dir.map(Path::to_path_buf),
        extra_roots.read_write.clone(),
        extra_roots.read_only.clone(),
        extra_roots.write_only.clone(),
    ) {
        Ok(_) => (true, None),
        Err(error) => (false, Some(error.to_string())),
    }
}

#[cfg(not(all(feature = "sandbox-landlock", target_os = "linux")))]
fn landlock_availability(
    _workspace_dir: Option<&Path>,
    _extra_roots: &SandboxExtraRoots,
) -> (bool, Option<String>) {
    (
        false,
        Some("the landlock backend is not compiled for this build".to_string()),
    )
}

fn sandbox_backend_name(backend: &SandboxBackend) -> &'static str {
    match backend {
        SandboxBackend::Auto => "auto",
        SandboxBackend::Landlock => "landlock",
        SandboxBackend::Firejail => "firejail",
        SandboxBackend::Bubblewrap => "bubblewrap",
        SandboxBackend::Docker => "docker",
        SandboxBackend::SandboxExec => "sandbox-exec",
        SandboxBackend::None => "none",
    }
}

/// Create a sandbox based on auto-detection or explicit config.
///
/// Takes a [`SandboxConfig`] (synthesized from the active risk profile via
/// `RiskProfileConfig::sandbox_config()`) and a resolved [`SandboxPolicy`]
/// (from `SandboxPolicy::from_risk_profile`). When the caller has set
/// `runtime.kind` to the native runtime, Docker must never be selected as the
/// sandbox backend during auto-detection — the user explicitly opted out of
/// container wrapping.
///
/// `policy` is accepted to establish a stable call-site contract but is not
/// yet forwarded to individual backends; sandbox selection is currently driven
/// solely by `SandboxConfig` and `runtime_kind`. It IS consulted for one
/// thing: deciding whether to warn that `deny_write`/`deny_read` are
/// unenforced (see `warn_if_denials_unenforced`).
pub fn create_sandbox(
    sandbox: &SandboxConfig,
    policy: &SandboxPolicy,
    runtime_kind: RuntimeKind,
    workspace_dir: Option<&Path>,
    extra_roots: &SandboxExtraRoots,
) -> Arc<dyn Sandbox> {
    let backend = &sandbox.backend;

    // If explicitly disabled, return noop
    if matches!(backend, SandboxBackend::None) || sandbox.enabled == Some(false) {
        warn_if_denials_unenforced(policy);
        return Arc::new(super::traits::NoopSandbox);
    }

    match backend {
        SandboxBackend::Auto | SandboxBackend::None => {
            let selected = detect_best_sandbox(
                runtime_kind,
                workspace_dir,
                extra_roots,
                &sandbox.image,
                &sandbox.firejail_args,
            );
            warn_if_denials_unenforced(policy);
            selected
        }
        requested => {
            let (selected, unavailable_reason) =
                configured_backend_selection(requested, runtime_kind, workspace_dir, extra_roots);
            if matches!(selected, SelectedSandboxBackend::DockerRuntime) {
                if matches!(requested, SandboxBackend::Docker) {
                    log_docker_sandbox_redundant_with_docker_runtime();
                } else {
                    log_requested_backend_unavailable_with_docker_runtime(selected_backend_label(
                        requested,
                    ));
                }
                warn_if_denials_unenforced(policy);
                return Arc::new(super::traits::NoopSandbox);
            }
            if let Some(built) = create_selected_sandbox(
                selected,
                workspace_dir,
                extra_roots,
                &sandbox.image,
                &sandbox.firejail_args,
            ) {
                warn_if_denials_unenforced(policy);
                return built;
            }
            log_requested_backend_unavailable(
                selected_backend_label(requested),
                unavailable_reason,
            );
            warn_if_denials_unenforced(policy);
            Arc::new(super::traits::NoopSandbox)
        }
    }
}

/// Whether `policy`'s `deny_write`/`deny_read` denials are NOT enforced by
/// any active sandbox backend. Currently always `true`: RFC 6996 made the
/// default write guardrails always-on, so every resolved policy carries
/// denials — and `create_selected_sandbox` does not forward `policy` to any
/// backend constructor (Landlock/Bubblewrap/Seatbelt/Docker/Firejail), so
/// enforcement against arbitrary shell/script child-process I/O is
/// application-layer-only (`SecurityPolicy`, `zeroclaw-config`) regardless of
/// which backend is selected, until per-backend OS sandbox wiring lands (see
/// the sandbox-policy RFC's Phase 2 rollout). Deliberately backend-name-agnostic
/// — a backend that merely *activates* does not yet *enforce* these fields;
/// once a backend PR wires `policy` through to its constructor, that backend
/// should gain a real capability signal here, not before. Pure predicate,
/// split out from [`warn_if_denials_unenforced`] so it is unit-testable
/// without a logging harness.
#[must_use]
fn sandbox_denials_unenforced(policy: &SandboxPolicy) -> bool {
    !policy.deny_write.is_empty() || !policy.deny_read.is_empty()
}

/// Emit a one-time-per-call WARN naming the enforcement gap when denials are
/// configured but no active backend can enforce them against shell/script
/// child-process I/O. See [`sandbox_denials_unenforced`].
fn warn_if_denials_unenforced(policy: &SandboxPolicy) {
    if sandbox_denials_unenforced(policy) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            "sandbox_policy denials are enforced for file tools only; shell child processes \
             are not confined (no OS sandbox backend forwards this policy yet)"
        );
    }
}

/// Auto-detect the best available sandbox.
///
/// When `runtime_kind` is the native runtime the caller has explicitly opted
/// out of container wrapping, so Docker is excluded from consideration even
/// if it is installed on the host.
fn detect_best_sandbox(
    runtime_kind: RuntimeKind,
    workspace_dir: Option<&Path>,
    extra_roots: &SandboxExtraRoots,
    image: &str,
    firejail_args: &[String],
) -> Arc<dyn Sandbox> {
    let selected = detect_best_backend(runtime_kind, workspace_dir, extra_roots);
    if matches!(selected, SelectedSandboxBackend::DockerRuntime) {
        log_auto_backend_selection(selected, runtime_kind);
        return Arc::new(super::traits::NoopSandbox);
    }
    if let Some(sandbox) =
        create_selected_sandbox(selected, workspace_dir, extra_roots, image, firejail_args)
    {
        log_auto_backend_selection(selected, runtime_kind);
        return sandbox;
    }

    log_auto_backend_selection(SelectedSandboxBackend::None, runtime_kind);
    Arc::new(super::traits::NoopSandbox)
}

#[cfg(target_os = "macos")]
struct FailedSeatbeltSandbox {
    error: std::io::Error,
}

#[cfg(target_os = "macos")]
impl Sandbox for FailedSeatbeltSandbox {
    fn wrap_command(&self, _cmd: &mut std::process::Command) -> std::io::Result<()> {
        self.check_initialization()
    }

    fn check_initialization(&self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            self.error.kind(),
            format!("Seatbelt initialization failed: {}", self.error),
        ))
    }

    fn is_available(&self) -> bool {
        false
    }

    fn name(&self) -> &str {
        "sandbox-exec"
    }

    fn description(&self) -> &str {
        "Seatbelt initialization failed; commands are blocked"
    }
}

#[cfg(target_os = "linux")]
fn firejail_args_rejected_description(error: &std::io::Error) -> String {
    zeroclaw_i18n::get_required_cli_string_with_args(
        "cli-security-status-sandbox-description-firejail-args-rejected",
        &[("reason", &error.to_string())],
    )
}

/// Firejail was selected but its configured `firejail_args` were rejected.
/// Running the command without them would present configured hardening as
/// active when it is not, and running it unsandboxed would drop the sandbox
/// altogether, so every command is refused with the reason instead.
#[cfg(target_os = "linux")]
struct RejectedFirejailArgsSandbox {
    error: std::io::Error,
    description: String,
}

#[cfg(target_os = "linux")]
impl Sandbox for RejectedFirejailArgsSandbox {
    fn wrap_command(&self, _cmd: &mut std::process::Command) -> std::io::Result<()> {
        self.check_initialization()
    }

    fn check_initialization(&self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            self.error.kind(),
            self.error.to_string(),
        ))
    }

    fn is_available(&self) -> bool {
        false
    }

    fn name(&self) -> &str {
        "firejail"
    }

    fn description(&self) -> &str {
        &self.description
    }
}

#[cfg(target_os = "linux")]
fn create_firejail_sandbox(firejail_args: &[String]) -> Option<Arc<dyn Sandbox>> {
    if let Err(error) = super::firejail::FirejailSandbox::validate_extra_args(firejail_args) {
        return Some(Arc::new(RejectedFirejailArgsSandbox {
            description: firejail_args_rejected_description(&error),
            error,
        }));
    }
    let args = firejail_args.to_vec();
    Some(build_selected(
        SelectedSandboxBackend::Firejail,
        move || super::firejail::FirejailSandbox::with_args(&args),
    ))
}

/// A backend was selected, but its launcher did not answer, or was gone, when
/// the sandbox was built. Running commands without the sandbox would drop it
/// for a reason that may soon have passed. Instead, each command builds it
/// again, and is refused for as long as that fails.
struct SilentLauncherSandbox<B> {
    backend: SelectedSandboxBackend,
    build: B,
}

impl<S, B> Sandbox for SilentLauncherSandbox<B>
where
    S: Sandbox,
    B: Fn() -> std::io::Result<S> + Send + Sync,
{
    fn wrap_command(&self, cmd: &mut std::process::Command) -> std::io::Result<()> {
        (self.build)()?.wrap_command(cmd)
    }

    fn wrap_shell_command(
        &self,
        cmd: &mut std::process::Command,
        shell_program: Option<&OsStr>,
    ) -> std::io::Result<()> {
        (self.build)()?.wrap_shell_command(cmd, shell_program)
    }

    fn is_available(&self) -> bool {
        false
    }

    fn name(&self) -> &str {
        self.backend.name()
    }

    fn description(&self) -> &str {
        "The sandbox launcher did not answer; commands are blocked until it does"
    }

    fn coding_cli_unsupported_reason(&self) -> Option<&'static str> {
        match (self.build)() {
            Ok(sandbox) => sandbox.coding_cli_unsupported_reason(),
            Err(_) => Some("the sandbox launcher did not answer"),
        }
    }
}

/// The sandbox of a selected backend. Building it asks the launcher again, and
/// whatever that says, the backend is not dropped any more: there would be no
/// sandbox at all in its place.
fn build_selected<S: Sandbox + 'static>(
    backend: SelectedSandboxBackend,
    build: impl Fn() -> std::io::Result<S> + Send + Sync + 'static,
) -> Arc<dyn Sandbox> {
    match build() {
        Ok(sandbox) => Arc::new(sandbox),
        Err(error) => {
            log_silent_launcher(backend, &error);
            Arc::new(SilentLauncherSandbox { backend, build })
        }
    }
}

fn create_selected_sandbox(
    selected: SelectedSandboxBackend,
    workspace_dir: Option<&Path>,
    extra_roots: &SandboxExtraRoots,
    image: &str,
    firejail_args: &[String],
) -> Option<Arc<dyn Sandbox>> {
    match selected {
        SelectedSandboxBackend::None => None,
        // The runtime container owns containment; no wrapper is constructed.
        SelectedSandboxBackend::DockerRuntime => None,
        SelectedSandboxBackend::Landlock => {
            #[cfg(all(feature = "sandbox-landlock", target_os = "linux"))]
            {
                super::landlock::LandlockSandbox::with_roots(
                    workspace_dir.map(Path::to_path_buf),
                    extra_roots.read_write.clone(),
                    extra_roots.read_only.clone(),
                    extra_roots.write_only.clone(),
                )
                .map(|sandbox| Arc::new(sandbox) as Arc<dyn Sandbox>)
                .ok()
            }
            #[cfg(not(all(feature = "sandbox-landlock", target_os = "linux")))]
            {
                // This Landlock branch does not consume extra roots when its
                // feature/platform implementation is unavailable.
                let _ = extra_roots;
                None
            }
        }
        SelectedSandboxBackend::Firejail => {
            #[cfg(target_os = "linux")]
            {
                create_firejail_sandbox(firejail_args)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = firejail_args;
                None
            }
        }
        SelectedSandboxBackend::Bubblewrap => {
            #[cfg(all(
                feature = "sandbox-bubblewrap",
                any(target_os = "linux", target_os = "macos")
            ))]
            {
                Some(build_selected(
                    selected,
                    super::bubblewrap::BubblewrapSandbox::new,
                ))
            }
            #[cfg(not(all(
                feature = "sandbox-bubblewrap",
                any(target_os = "linux", target_os = "macos")
            )))]
            {
                None
            }
        }
        SelectedSandboxBackend::Docker => {
            let (image, workspace) = (image.to_string(), workspace_dir.map(Path::to_path_buf));
            Some(build_selected(selected, move || match workspace.clone() {
                Some(ws) => super::docker::DockerSandbox::with_workspace(image.clone(), ws),
                None => super::docker::DockerSandbox::with_image(image.clone()),
            }))
        }
        SelectedSandboxBackend::SandboxExec => {
            #[cfg(target_os = "macos")]
            {
                let result = super::seatbelt::SeatbeltSandbox::with_roots(
                    workspace_dir,
                    &extra_roots.read_write,
                    &extra_roots.read_only,
                    &extra_roots.write_only,
                    &extra_roots.forbidden,
                );
                // Once Seatbelt is selected, initialization failure must block
                // execution rather than trigger the unsandboxed fallback.
                let sandbox: Arc<dyn Sandbox> = match result {
                    Ok(sandbox) => Arc::new(sandbox),
                    Err(error) => Arc::new(FailedSeatbeltSandbox { error }),
                };
                Some(sandbox)
            }
            #[cfg(not(target_os = "macos"))]
            {
                None
            }
        }
    }
}

fn selected_backend_label(backend: &SandboxBackend) -> &'static str {
    match backend {
        SandboxBackend::Auto => "Auto",
        SandboxBackend::Landlock => "Landlock",
        SandboxBackend::Firejail => "Firejail",
        SandboxBackend::Bubblewrap => "Bubblewrap",
        SandboxBackend::Docker => "Docker",
        SandboxBackend::SandboxExec => "sandbox-exec",
        SandboxBackend::None => "None",
    }
}

fn log_requested_backend_unavailable(label: &'static str, reason: Option<String>) {
    let detail = match reason {
        Some(reason) => format!(
            "{label} requested but not available ({reason}), falling back to application-layer"
        ),
        None => {
            format!("{label} requested but not available, falling back to application-layer")
        }
    };
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
        &detail
    );
}

fn log_silent_launcher(backend: SelectedSandboxBackend, error: &std::io::Error) {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({
                "backend": backend.name(),
                "error": error.to_string(),
            })),
        "sandbox launcher did not answer; commands are refused until it does"
    );
}

fn log_requested_backend_unavailable_with_docker_runtime(label: &'static str) {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
        &format!(
            "{label} requested but not available; Docker runtime container isolation remains active"
        )
    );
}

fn log_docker_sandbox_redundant_with_docker_runtime() {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
        "Docker sandbox skipped: runtime.kind = \"docker\" already runs commands in a container; \
         a nested Docker sandbox would double-wrap the command"
    );
}

fn log_auto_backend_selection(selected: SelectedSandboxBackend, runtime_kind: RuntimeKind) {
    match selected {
        SelectedSandboxBackend::None => {
            if matches!(runtime_kind, RuntimeKind::Native) {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                    "Docker sandbox skipped: runtime.kind = \"native\" overrides auto-detection"
                );
            }
            if matches!(runtime_kind, RuntimeKind::Docker) {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                    "No additional sandbox backend available; Docker runtime still provides container isolation"
                );
            } else {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                    "No sandbox backend available, using application-layer security"
                );
            }
        }
        SelectedSandboxBackend::DockerRuntime => {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "Docker runtime provides container isolation; no additional sandbox wrapper needed"
            );
        }
        SelectedSandboxBackend::Landlock => {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "Landlock sandbox enabled (Linux kernel 5.13+)"
            );
        }
        SelectedSandboxBackend::Firejail => {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "Firejail sandbox enabled"
            );
        }
        SelectedSandboxBackend::Bubblewrap => {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "Bubblewrap sandbox enabled"
            );
        }
        SelectedSandboxBackend::Docker => {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "Docker sandbox enabled"
            );
        }
        SelectedSandboxBackend::SandboxExec => {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "macOS sandbox-exec (Seatbelt) enabled"
            );
        }
    }
}

#[cfg(target_os = "linux")]
pub fn linux_memcg_available() -> bool {
    use std::path::Path;

    if Path::new("/sys/fs/cgroup/memory.max").exists() {
        return true;
    }
    if Path::new("/sys/fs/cgroup/memory/memory.limit_in_bytes").exists() {
        return true;
    }
    if let Ok(content) = std::fs::read_to_string("/proc/cgroups") {
        for line in content.lines() {
            if line.starts_with('#') {
                continue;
            }
            let mut cols = line.split_whitespace();
            let name = cols.next().unwrap_or("");
            let _hierarchy = cols.next();
            let _num_cgroups = cols.next();
            let enabled = cols.next().unwrap_or("0");
            if name == "memory" && enabled == "1" {
                return true;
            }
        }
    }
    false
}

/// Non-Linux stub — always returns false.
/// Exists so the symbol compiles on all platforms (used in cross-platform tests).
#[cfg(not(target_os = "linux"))]
pub fn linux_memcg_available() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::policy::SandboxPolicy;
    use zeroclaw_config::schema::DEFAULT_SANDBOX_IMAGE;

    fn default_policy() -> SandboxPolicy {
        SandboxPolicy::default()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn failed_seatbelt_preserves_error_and_rejects_repeated_commands() {
        let sandbox = FailedSeatbeltSandbox {
            error: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "policy unavailable"),
        };
        assert!(!sandbox.is_available());
        assert_eq!(sandbox.name(), "sandbox-exec");
        let initialization_error = sandbox.check_initialization().unwrap_err();
        assert_eq!(
            initialization_error.kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            initialization_error.to_string(),
            "Seatbelt initialization failed: policy unavailable"
        );
        for _ in 0..2 {
            let mut command = std::process::Command::new("/bin/echo");
            command.arg("must not run");
            let error = sandbox.wrap_command(&mut command).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(
                error
                    .to_string()
                    .contains("Seatbelt initialization failed: policy unavailable")
            );
            assert_eq!(command.get_program(), "/bin/echo");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_factory_keeps_resolution_failures_confined() {
        if !Path::new(super::super::seatbelt::SANDBOX_EXEC_PATH).is_file() {
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let cycle = fixture.path().join("cycle");
        std::os::unix::fs::symlink("cycle", &cycle).unwrap();
        let extra_roots = SandboxExtraRoots {
            read_only: vec![cycle],
            ..SandboxExtraRoots::default()
        };
        // With Bubblewrap disabled, macOS auto-selection chooses Seatbelt.
        let backends = [
            SandboxBackend::SandboxExec,
            #[cfg(not(feature = "sandbox-bubblewrap"))]
            SandboxBackend::Auto,
        ];
        for backend in backends {
            let mut config = SandboxConfig {
                enabled: Some(true),
                backend,
                firejail_args: Vec::new(),
                ..SandboxConfig::default()
            };
            let sandbox = create_sandbox(
                &config,
                &default_policy(),
                RuntimeKind::Native,
                Some(fixture.path()),
                &extra_roots,
            );
            assert_eq!(sandbox.name(), "sandbox-exec");
            assert!(!sandbox.is_available());
            assert!(sandbox.check_initialization().is_err());
            let mut command = std::process::Command::new("/bin/echo");
            let error = sandbox.wrap_command(&mut command).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Seatbelt root symlink limit exceeded")
            );

            config.enabled = Some(false);
            let disabled = create_sandbox(
                &config,
                &default_policy(),
                RuntimeKind::Native,
                Some(fixture.path()),
                &extra_roots,
            );
            assert_eq!(disabled.name(), "none");
            assert!(disabled.check_initialization().is_ok());
            assert!(disabled.wrap_command(&mut command).is_ok());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_factory_still_wraps_valid_roots() {
        if !Path::new(super::super::seatbelt::SANDBOX_EXEC_PATH).is_file() {
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let config = SandboxConfig {
            enabled: Some(true),
            backend: SandboxBackend::SandboxExec,
            firejail_args: Vec::new(),
            ..SandboxConfig::default()
        };
        let sandbox = create_sandbox(
            &config,
            &default_policy(),
            RuntimeKind::Native,
            Some(fixture.path()),
            &SandboxExtraRoots::default(),
        );
        assert_eq!(sandbox.name(), "sandbox-exec");
        assert!(sandbox.is_available());
        let mut command = std::process::Command::new("/bin/echo");
        sandbox.wrap_command(&mut command).unwrap();
        assert_eq!(
            command.get_program(),
            super::super::seatbelt::SANDBOX_EXEC_PATH
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn selected_firejail_with_rejected_args_blocks_commands_instead_of_dropping_them() {
        // The args are checked before Firejail is probed, so this
        // holds whether or not firejail is installed.
        let sandbox = create_selected_sandbox(
            SelectedSandboxBackend::Firejail,
            None,
            &SandboxExtraRoots::default(),
            DEFAULT_SANDBOX_IMAGE,
            &[
                "--net=none".to_string(),
                "--profile=/tmp/weaker.profile".to_string(),
            ],
        )
        .expect("rejected firejail_args must not fall back to no sandbox");
        assert_eq!(sandbox.name(), "firejail");
        assert!(!sandbox.is_available());
        let mut command = std::process::Command::new("/bin/echo");
        let error = sandbox.wrap_command(&mut command).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("--profile"), "{error}");
        assert_eq!(command.get_program(), "/bin/echo");
        assert!(sandbox.check_initialization().is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn firejail_posture_reports_rejected_args() {
        let rejected = firejail_args_description(
            SelectedSandboxBackend::Firejail,
            &["--ignore=noroot".to_string()],
        )
        .expect("rejected args are reported");
        let reason = super::super::firejail::FirejailSandbox::validate_extra_args(&[
            "--ignore=noroot".to_string(),
        ])
        .unwrap_err()
        .to_string();
        assert_eq!(
            rejected,
            zeroclaw_i18n::get_required_cli_string_with_args(
                "cli-security-status-sandbox-description-firejail-args-rejected",
                &[("reason", &reason)],
            )
        );
        assert!(rejected.contains("--ignore"), "{rejected}");
        assert_eq!(
            firejail_args_description(
                SelectedSandboxBackend::Firejail,
                &["--net=none".to_string()]
            ),
            None
        );
        assert_eq!(
            firejail_args_description(
                SelectedSandboxBackend::Landlock,
                &["--ignore=noroot".to_string()]
            ),
            None,
            "firejail_args only matter when Firejail is the active backend"
        );
    }

    /// Sandbox launchers of a test's own. They are resolved on this process's
    /// `PATH`, so the test runs again in a child process that finds them there.
    #[cfg(unix)]
    struct TestLaunchers(PathBuf);

    #[cfg(unix)]
    impl TestLaunchers {
        const VAR: &str = "ZEROCLAW_TEST_SANDBOX_LAUNCHERS";
        /// How long a launcher that is meant to answer has for it. macOS checks
        /// a new script before it first runs, and on a busy machine that has
        /// taken longer than the limit outside of tests.
        const PATIENCE: std::time::Duration = std::time::Duration::from_secs(60);

        /// The launchers, each running `script`, in the child process. `None`
        /// in the calling test, once the child has run the same test and
        /// passed.
        fn on_path(script: &str) -> Option<Self> {
            if let Some(bin) = std::env::var_os(Self::VAR) {
                super::super::launcher::TEST_LIMIT.set(Some(Self::PATIENCE));
                return Some(Self(bin.into()));
            }
            let test_name = std::thread::current()
                .name()
                .expect("named lib test")
                .to_owned();
            let bin = tempfile::TempDir::new().expect("tempdir");
            for launcher in ["docker", "firejail", "bwrap"] {
                Self::install(&bin.path().join(launcher), script);
            }
            let output =
                std::process::Command::new(std::env::current_exe().expect("lib test executable"))
                    .args(["--exact", &test_name, "--test-threads=1", "--nocapture"])
                    .env(Self::VAR, bin.path())
                    .env("PATH", bin.path())
                    .stdin(std::process::Stdio::null())
                    .output()
                    .expect("run the test with its own launchers");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            None
        }

        fn install(launcher: &Path, script: &str) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(launcher, script).unwrap();
            std::fs::set_permissions(launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        /// The backends that have a launcher here, its name, and what it is
        /// asked before a command runs.
        fn backends(&self) -> &'static [(SandboxBackend, &'static str, &'static [&'static str])] {
            &[
                (SandboxBackend::Docker, "docker", &["--version"]),
                #[cfg(target_os = "linux")]
                (
                    SandboxBackend::Firejail,
                    "firejail",
                    &["--version", "--help"],
                ),
                #[cfg(all(
                    feature = "sandbox-bubblewrap",
                    any(target_os = "linux", target_os = "macos")
                ))]
                (
                    SandboxBackend::Bubblewrap,
                    "bwrap",
                    &["--version", "--help"],
                ),
            ]
        }
    }

    #[cfg(unix)]
    fn create(backend: &SandboxBackend) -> Arc<dyn Sandbox> {
        let config = SandboxConfig {
            enabled: Some(true),
            backend: backend.clone(),
            ..SandboxConfig::default()
        };
        create_sandbox(
            &config,
            &default_policy(),
            RuntimeKind::Native,
            None,
            &SandboxExtraRoots::default(),
        )
    }

    /// A selected backend whose launcher does not answer refuses commands. It
    /// is not taken for a missing one, which would leave the commands without
    /// any sandbox, and it works as soon as the launcher answers.
    #[cfg(unix)]
    #[test]
    fn a_silent_launcher_has_commands_refused_until_it_answers() {
        let Some(launchers) = TestLaunchers::on_path(
            "#!/bin/sh\n[ -e \"${0%/*}/answers$1\" ] || exec /bin/sleep 60\n",
        ) else {
            return;
        };
        let limit = &super::super::launcher::TEST_LIMIT;
        for (backend, launcher, questions) in launchers.backends() {
            limit.set(Some(std::time::Duration::from_millis(200)));
            let sandbox = create(backend);
            assert_eq!(sandbox.name(), sandbox_backend_name(backend));
            assert!(
                sandbox.check_initialization().is_ok(),
                "{launcher}: only commands are refused"
            );
            assert!(sandbox.coding_cli_unsupported_reason().is_some());
            let mut command = std::process::Command::new("/bin/echo");
            let answer = |question: &str| launchers.0.join(format!("answers{question}"));
            for question in *questions {
                let refusal = sandbox.wrap_command(&mut command).unwrap_err();
                assert!(
                    super::super::launcher::unheard(&refusal)
                        && refusal.to_string().contains(launcher),
                    "{launcher} {question}: {refusal}"
                );
                assert_eq!(command.get_program(), "/bin/echo");
                std::fs::write(answer(question), "").unwrap();
            }
            limit.set(Some(TestLaunchers::PATIENCE));
            sandbox.wrap_command(&mut command).unwrap();
            assert_eq!(
                Path::new(command.get_program()).file_name(),
                Some(OsStr::new(launcher)),
                "the command goes through the launcher once it answers"
            );
            for question in *questions {
                std::fs::remove_file(answer(question)).unwrap();
            }
        }
    }

    /// This process can be short of file descriptors or threads when it asks a
    /// launcher something, or get only a part of the answer, and a launcher can
    /// be there but not start, or be gone once its backend is selected. None of
    /// this is taken for a missing backend, and no command is wrapped with less
    /// protection than the backend has.
    #[cfg(unix)]
    #[test]
    fn a_launcher_that_could_not_be_heard_is_not_taken_for_a_missing_one() {
        const SCRIPT: &str = "#!/bin/sh\n[ ! -e \"${0%/*}/killed\" ] || kill -9 $$\n";
        let Some(launchers) = TestLaunchers::on_path(SCRIPT) else {
            return;
        };
        let mut open_files = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: the pointer is to a local that outlives the call.
        let read = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut open_files) };
        assert_eq!(read, 0);
        let no_files = |short: bool| {
            let mut limit = open_files;
            if short {
                limit.rlim_cur = 0;
            }
            // SAFETY: as above. This process runs no other test.
            let set = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) };
            assert_eq!(set, 0);
        };
        let no_threads = |short: bool| super::super::launcher::TEST_NO_READERS.set(short);
        let no_end = |short: bool| super::super::launcher::TEST_CUT_SHORT.set(short);
        let no_life = |short: bool| {
            let killed = launchers.0.join("killed");
            if short {
                std::fs::write(killed, "").unwrap();
            } else {
                std::fs::remove_file(killed).unwrap();
            }
        };
        let launchers_run = |script: &'static str| {
            let launchers = &launchers;
            move |short: bool| {
                for (_, launcher, _) in launchers.backends() {
                    let script = if short { script } else { SCRIPT };
                    TestLaunchers::install(&launchers.0.join(launcher), script);
                }
            }
        };
        let no_interpreter = launchers_run("#!/missing/sh\n");
        let env_finds_none = launchers_run("#!/usr/bin/env missing-sh\n");
        let no_version = launchers_run("#!/bin/sh\nexit 126\n");
        let gone_once_selected = launchers_run("#!/bin/sh\n/bin/rm \"$0\"\nexit 127\n");
        let shortages: [(&str, &dyn Fn(bool)); 8] = [
            ("files", &no_files),
            ("threads", &no_threads),
            ("end of the answer", &no_end),
            ("launcher left alive", &no_life),
            ("interpreter for the launcher", &no_interpreter),
            ("interpreter that env can find", &env_finds_none),
            ("version for a shim to run", &no_version),
            ("launcher once it is selected", &gone_once_selected),
        ];
        let echo = || std::process::Command::new("/bin/echo");
        for (backend, launcher, questions) in launchers.backends() {
            let built_before = create(backend);
            for (what, short_of) in shortages {
                short_of(true);
                let sandbox = create(backend);
                let refused = sandbox.wrap_command(&mut echo()).is_err();
                let refused_before = built_before.wrap_command(&mut echo()).is_err();
                short_of(false);
                assert_eq!(sandbox.name(), sandbox_backend_name(backend), "no {what}");
                assert!(refused, "{launcher}, no {what}");
                assert_eq!(
                    refused_before,
                    questions.contains(&"--help"),
                    "{launcher}, no {what}: a command is refused if its wrap asks something"
                );
                let mut command = echo();
                sandbox.wrap_command(&mut command).unwrap();
                assert_eq!(
                    Path::new(command.get_program()).file_name(),
                    Some(OsStr::new(launcher)),
                    "the command goes through the launcher once it is heard"
                );
            }
            std::fs::remove_file(launchers.0.join(launcher)).unwrap();
            assert_eq!(create(backend).name(), "none", "{launcher} is missing");
        }
    }

    #[test]
    fn detect_best_sandbox_returns_something() {
        let sandbox = detect_best_sandbox(
            RuntimeKind::Native,
            None,
            &SandboxExtraRoots::default(),
            DEFAULT_SANDBOX_IMAGE,
            &[],
        );
        // Should always return at least NoopSandbox
        assert!(sandbox.is_available());
    }

    #[test]
    fn explicit_none_returns_noop() {
        let sandbox_cfg = SandboxConfig {
            enabled: Some(false),
            backend: SandboxBackend::None,
            firejail_args: Vec::new(),
            ..SandboxConfig::default()
        };
        let sandbox = create_sandbox(
            &sandbox_cfg,
            &default_policy(),
            RuntimeKind::Native,
            None,
            &SandboxExtraRoots::default(),
        );
        assert_eq!(sandbox.name(), "none");
    }

    #[test]
    fn explicit_none_posture_returns_noop_without_fallback() {
        let sandbox_cfg = SandboxConfig {
            enabled: Some(false),
            backend: SandboxBackend::None,
            firejail_args: Vec::new(),
            ..SandboxConfig::default()
        };
        let posture = sandbox_posture(
            &sandbox_cfg,
            RuntimeKind::Native,
            None,
            &SandboxExtraRoots::default(),
        );
        assert_eq!(posture.requested_backend, "none");
        assert_eq!(posture.active_backend, "none");
        assert!(!posture.fallback);
    }

    #[test]
    fn auto_mode_detects_something() {
        let sandbox_cfg = SandboxConfig {
            enabled: None,
            backend: SandboxBackend::Auto,
            firejail_args: Vec::new(),
            ..SandboxConfig::default()
        };
        let sandbox = create_sandbox(
            &sandbox_cfg,
            &default_policy(),
            RuntimeKind::Native,
            None,
            &SandboxExtraRoots::default(),
        );
        // Should return some sandbox (at least NoopSandbox)
        assert!(sandbox.is_available());
    }

    #[test]
    fn native_runtime_with_auto_sandbox_never_selects_docker() {
        // When runtime.kind = "native", Docker must be skipped in auto-detection
        // even when Docker is installed on the host. The sandbox must be
        // NoopSandbox or something OS-native (Landlock, Firejail, Seatbelt).
        let sandbox = detect_best_sandbox(
            RuntimeKind::Native,
            None,
            &SandboxExtraRoots::default(),
            DEFAULT_SANDBOX_IMAGE,
            &[],
        );
        assert_ne!(sandbox.name(), "docker");
    }

    #[test]
    fn native_runtime_auto_posture_never_selects_docker() {
        let sandbox_cfg = SandboxConfig {
            enabled: None,
            backend: SandboxBackend::Auto,
            firejail_args: Vec::new(),
            ..SandboxConfig::default()
        };
        let posture = sandbox_posture(
            &sandbox_cfg,
            RuntimeKind::Native,
            None,
            &SandboxExtraRoots::default(),
        );
        assert_ne!(posture.active_backend, "docker");
    }

    #[test]
    fn auto_posture_reports_same_backend_as_runtime_factory() {
        let sandbox_cfg = SandboxConfig {
            enabled: None,
            backend: SandboxBackend::Auto,
            firejail_args: Vec::new(),
            ..SandboxConfig::default()
        };
        let sandbox = create_sandbox(
            &sandbox_cfg,
            &default_policy(),
            RuntimeKind::Native,
            None,
            &SandboxExtraRoots::default(),
        );
        let posture = sandbox_posture(
            &sandbox_cfg,
            RuntimeKind::Native,
            None,
            &SandboxExtraRoots::default(),
        );

        assert_eq!(posture.active_backend, sandbox.name());
    }

    #[test]
    fn explicit_docker_backend_is_not_blocked_by_native_runtime() {
        // Even with runtime.kind = "native", explicit `backend = "docker"` in config
        // is respected. Only the auto-detect path is gated by runtime_kind.
        let sandbox_cfg = SandboxConfig {
            enabled: None,
            backend: SandboxBackend::Docker,
            firejail_args: Vec::new(),
            ..SandboxConfig::default()
        };
        let sandbox = create_sandbox(
            &sandbox_cfg,
            &default_policy(),
            RuntimeKind::Native,
            None,
            &SandboxExtraRoots::default(),
        );
        // If Docker is available, it will be selected; if not, NoopSandbox fallback.
        assert!(matches!(sandbox.name(), "docker" | "none"));
    }

    #[test]
    fn docker_runtime_auto_selection_skips_available_docker_backend() {
        let selected = detect_best_backend_with(RuntimeKind::Docker, |backend| {
            matches!(backend, SelectedSandboxBackend::Docker)
        });

        assert_eq!(selected, SelectedSandboxBackend::DockerRuntime);
    }

    #[test]
    fn docker_runtime_auto_selection_reports_runtime_containment_when_nothing_available() {
        let selected = detect_best_backend_with(RuntimeKind::Docker, |_| false);

        assert_eq!(selected, SelectedSandboxBackend::DockerRuntime);
    }

    #[test]
    fn native_runtime_auto_selection_reports_none_when_nothing_available() {
        let selected = detect_best_backend_with(RuntimeKind::Native, |_| false);

        assert_eq!(selected, SelectedSandboxBackend::None);
    }

    #[test]
    fn native_runtime_auto_selection_skips_available_docker_backend() {
        let selected = detect_best_backend_with(RuntimeKind::Native, |backend| {
            matches!(backend, SelectedSandboxBackend::Docker)
        });

        assert_eq!(selected, SelectedSandboxBackend::None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_auto_selection_keeps_a_coding_cli_capable_backend() {
        // bubblewrap declares `coding_cli_unsupported_reason`, so auto-selecting
        // it ahead of firejail rejects coding CLI commands that previously ran.
        // Selection must keep the capable backend until it can consult backend
        // capabilities, not just reachability.
        let selected = detect_best_backend_with(RuntimeKind::Native, |backend| {
            matches!(
                backend,
                SelectedSandboxBackend::Bubblewrap | SelectedSandboxBackend::Firejail
            )
        });

        assert_eq!(selected, SelectedSandboxBackend::Firejail);
    }

    #[test]
    fn firejail_keeps_the_generic_warning() {
        let (_, reason) = configured_backend_selection(
            &SandboxBackend::Firejail,
            RuntimeKind::Native,
            None,
            &SandboxExtraRoots::default(),
        );

        assert!(reason.is_none(), "Firejail must keep the generic warning");
    }

    /// Landlock explains its own refusal now, and the explanation has to be
    /// checked against the same question the backend asks the kernel, not
    /// against an expectation of silence.
    ///
    /// Before the hard kernel probe there genuinely was no reason to give:
    /// the crate worked best-effort, a kernel without Landlock still produced
    /// an empty ruleset, and selection stayed quiet. The earlier test pinned
    /// that silence, so it failed on every host where Landlock is not enforced
    /// (Astra 1.8.7 builds it but keeps it out of the LSM list) and passed
    /// without checking anything where it is. It measured the runner's kernel
    /// rather than the code.
    #[test]
    fn landlock_explains_itself_exactly_when_the_kernel_will_not_enforce_it() {
        let (_, reason) = configured_backend_selection(
            &SandboxBackend::Landlock,
            RuntimeKind::Native,
            None,
            &SandboxExtraRoots::default(),
        );

        let enforced = landlock_available(None, &SandboxExtraRoots::default());
        assert_eq!(
            reason.is_none(),
            enforced,
            "the kernel {} enforce, yet the reason was {}given: {reason:?}",
            if enforced { "does" } else { "does not" },
            if reason.is_none() { "not " } else { "" }
        );
    }

    #[cfg(not(feature = "sandbox-bubblewrap"))]
    #[test]
    fn bubblewrap_missing_from_the_build_reports_that_reason() {
        let (selected, reason) = configured_backend_selection(
            &SandboxBackend::Bubblewrap,
            RuntimeKind::Native,
            None,
            &SandboxExtraRoots::default(),
        );

        assert_eq!(selected, SelectedSandboxBackend::None);
        let reason = reason.expect("a build without bubblewrap must explain the rejection");
        assert!(reason.contains("not compiled"), "{reason}");
    }

    #[cfg(all(feature = "sandbox-bubblewrap", target_os = "linux"))]
    #[test]
    fn bubblewrap_launcher_probe_failure_explains_the_rejection() {
        // The launcher probe resolves `bwrap` from this process's PATH, so
        // isolate the test the same way the bootstrap capture tests do: re-run
        // only this test in a child whose PATH cannot contain a launcher.
        let test_name = std::thread::current()
            .name()
            .expect("named lib test")
            .to_owned();
        const CHILD: &str = "ZEROCLAW_TEST_BWRAP_PROBE_CHILD";
        if std::env::var(CHILD).as_deref() != Ok(test_name.as_str()) {
            let empty_path = tempfile::TempDir::new().expect("tempdir");
            let output =
                std::process::Command::new(std::env::current_exe().expect("lib test executable"))
                    .args(["--exact", &test_name, "--test-threads=1", "--nocapture"])
                    .env(CHILD, &test_name)
                    .env("PATH", empty_path.path())
                    .stdin(std::process::Stdio::null())
                    .output()
                    .expect("run isolated bubblewrap probe test");
            assert!(
                output.status.success(),
                "isolated bubblewrap probe failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            print!("{}", String::from_utf8_lossy(&output.stdout));
            return;
        }

        let (selected, reason) = configured_backend_selection(
            &SandboxBackend::Bubblewrap,
            RuntimeKind::Native,
            None,
            &SandboxExtraRoots::default(),
        );

        assert_eq!(selected, SelectedSandboxBackend::None);
        let reason = reason.expect("a failed launcher probe must explain the rejection");
        assert!(reason.to_lowercase().contains("bwrap"), "{reason}");
    }

    #[test]
    fn explicit_docker_backend_creates_no_extra_wrapper_on_docker_runtime() {
        let sandbox_cfg = SandboxConfig {
            enabled: None,
            backend: SandboxBackend::Docker,
            firejail_args: Vec::new(),
            ..SandboxConfig::default()
        };

        let sandbox = create_sandbox(
            &sandbox_cfg,
            &default_policy(),
            RuntimeKind::Docker,
            None,
            &SandboxExtraRoots::default(),
        );

        assert_eq!(sandbox.name(), "none");
    }

    #[test]
    fn explicit_docker_posture_reports_runtime_containment_on_docker_runtime() {
        let sandbox_cfg = SandboxConfig {
            enabled: None,
            backend: SandboxBackend::Docker,
            firejail_args: Vec::new(),
            ..SandboxConfig::default()
        };

        let posture = sandbox_posture(
            &sandbox_cfg,
            RuntimeKind::Docker,
            None,
            &SandboxExtraRoots::default(),
        );

        assert_eq!(posture.requested_backend, "docker");
        assert_eq!(posture.active_backend, "docker-runtime");
        assert_eq!(
            posture.active_description,
            zeroclaw_i18n::get_required_cli_string(
                "cli-security-status-sandbox-description-docker-runtime"
            )
        );
        assert!(
            !posture.fallback,
            "Docker runtime honors the requested containment; it is not a fallback"
        );
    }

    #[test]
    fn disabled_optional_sandbox_still_reports_docker_runtime_containment() {
        let sandbox_cfg = SandboxConfig {
            enabled: Some(false),
            backend: SandboxBackend::Auto,
            firejail_args: Vec::new(),
            ..SandboxConfig::default()
        };

        let posture = sandbox_posture(
            &sandbox_cfg,
            RuntimeKind::Docker,
            None,
            &SandboxExtraRoots::default(),
        );

        assert_eq!(posture.requested_backend, "auto");
        assert_eq!(posture.active_backend, "docker-runtime");
        assert!(!posture.fallback);
    }

    #[test]
    fn absent_optional_sandbox_still_reports_docker_runtime_containment() {
        let sandbox_cfg = SandboxConfig {
            enabled: None,
            backend: SandboxBackend::None,
            firejail_args: Vec::new(),
            ..SandboxConfig::default()
        };

        let posture = sandbox_posture(
            &sandbox_cfg,
            RuntimeKind::Docker,
            None,
            &SandboxExtraRoots::default(),
        );

        assert_eq!(posture.requested_backend, "none");
        assert_eq!(posture.active_backend, "docker-runtime");
        assert!(!posture.fallback);
    }

    #[test]
    fn unavailable_explicit_backend_falls_back_to_docker_runtime_containment() {
        let selected = configured_backend_selection_with(
            &SandboxBackend::SandboxExec,
            RuntimeKind::Docker,
            |_| false,
        );

        assert_eq!(selected, SelectedSandboxBackend::DockerRuntime);
        let posture =
            sandbox_posture_result("sandbox-exec", selected.name(), selected.description());
        assert_eq!(posture.active_backend, "docker-runtime");
        assert!(posture.fallback);
    }

    #[test]
    fn docker_runtime_auto_posture_never_reports_application_layer_only() {
        let sandbox_cfg = SandboxConfig {
            enabled: None,
            backend: SandboxBackend::Auto,
            firejail_args: Vec::new(),
            ..SandboxConfig::default()
        };

        let posture = sandbox_posture(
            &sandbox_cfg,
            RuntimeKind::Docker,
            None,
            &SandboxExtraRoots::default(),
        );

        // Depending on the host an OS-native backend may be active, but the
        // posture must never degrade to "none" (containment is not lost) nor
        // nest a second Docker layer.
        assert_ne!(posture.active_backend, "none");
        assert_ne!(posture.active_backend, "docker");
        assert!(!posture.fallback);
    }

    #[test]
    fn only_docker_sandbox_conflicts_with_docker_runtime() {
        assert!(!sandbox_backend_compatible_with_runtime(
            SelectedSandboxBackend::Docker,
            RuntimeKind::Docker,
        ));
        assert!(sandbox_backend_compatible_with_runtime(
            SelectedSandboxBackend::Docker,
            RuntimeKind::Native,
        ));
        assert!(sandbox_backend_compatible_with_runtime(
            SelectedSandboxBackend::SandboxExec,
            RuntimeKind::Docker,
        ));
    }

    #[test]
    fn linux_memcg_available_returns_bool() {
        let _result: bool = linux_memcg_available();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_memcg_cgroup_v2_path_probe_does_not_panic() {
        let _ = std::path::Path::new("/sys/fs/cgroup/memory.max").exists();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_memcg_proc_cgroups_parses_without_panic() {
        if let Ok(content) = std::fs::read_to_string("/proc/cgroups") {
            let _found = content.lines().filter(|l| !l.starts_with('#')).any(|l| {
                let mut f = l.split_whitespace();
                let name = f.next().unwrap_or("");
                let _hier = f.next();
                let _num = f.next();
                let enabled = f.next().unwrap_or("0");
                name == "memory" && enabled == "1"
            });
        }
    }

    // ── sandbox_policy denial enforcement-gap WARN (Blocker 2c) ──────────
    //
    // Withhold-and-document scope decision: `deny_write`/`deny_read` are
    // enforced today for file tools only (`SecurityPolicy` in
    // `zeroclaw-config`), never for arbitrary shell/script child-process I/O,
    // until per-backend OS sandbox wiring lands (RFC 6996 Phase 2, one PR
    // per backend — Bubblewrap/Landlock/Seatbelt). `sandbox_denials_unenforced`
    // is the pure predicate `warn_if_denials_unenforced` gates on; there is no
    // log-capture harness in this crate, so these tests exercise the
    // predicate directly rather than asserting on emitted log records — the
    // predicate IS the enforcement-owner contract this WARN exists to name.

    #[test]
    fn sandbox_denials_unenforced_when_deny_write_configured() {
        let policy = default_policy();
        assert!(
            !policy.deny_write.is_empty(),
            "default profile carries the mandatory deny_write guardrail list"
        );
        assert!(sandbox_denials_unenforced(&policy));
    }

    #[test]
    fn sandbox_denials_unenforced_when_deny_read_configured() {
        let mut policy = default_policy();
        policy.deny_write = Vec::new();
        policy.deny_read = vec![std::path::PathBuf::from("/secret")];
        assert!(sandbox_denials_unenforced(&policy));
    }

    #[test]
    fn sandbox_denials_unenforced_true_regardless_of_backend_name() {
        // No backend constructor receives `policy` today (`create_selected_sandbox`
        // takes only workspace_dir: landlock/bubblewrap/sandbox-exec/docker/
        // firejail all wire the same as "none" here), so the predicate takes
        // no backend argument at all — an active-looking backend must not
        // suppress the warning. A prior revision of this test asserted the
        // opposite and was itself the bug: it treated backend presence as
        // proof of enforcement.
        let policy = default_policy();
        assert!(!policy.deny_write.is_empty());
        assert!(sandbox_denials_unenforced(&policy));
    }

    #[test]
    fn sandbox_denials_unenforced_false_when_no_denials_configured() {
        let mut policy = default_policy();
        policy.deny_write = Vec::new();
        policy.deny_read = Vec::new();
        assert!(!sandbox_denials_unenforced(&policy));
    }

    #[test]
    fn create_sandbox_with_denials_and_explicit_none_backend_does_not_panic() {
        // Exercises the actual create_sandbox call site (not just the
        // predicate) to confirm the WARN wiring compiles and runs without
        // requiring the discarded `_policy` binding removed in this change.
        let sandbox_cfg = SandboxConfig {
            enabled: Some(false),
            backend: SandboxBackend::None,
            firejail_args: Vec::new(),
            ..SandboxConfig::default()
        };
        let sandbox = create_sandbox(
            &sandbox_cfg,
            &default_policy(),
            RuntimeKind::Native,
            None,
            &SandboxExtraRoots::default(),
        );
        assert_eq!(sandbox.name(), "none");
    }
}
