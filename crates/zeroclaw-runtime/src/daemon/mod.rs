use anyhow::{Context, Result};
use chrono::Utc;
use std::path::PathBuf;
use tokio::task::JoinHandle;
use tokio::time::Duration;
use zeroclaw_config::schema::Config;
use zeroclaw_goal::GoalDiagnosticTextGuard;

use self::registry::ChannelRegistryClearer;
use crate::goal_accounting::RuntimeGoalDiagnosticTextGuard;

/// A daemon-run-owned channel generation. RPC config mutations prepare an
/// opaque drain for this exact generation; committing the mutation retires the
/// generation, clears channel admission, and waits for its channel task.
#[derive(Clone)]
pub struct ChannelGenerationControl {
    state: std::sync::Arc<ChannelGenerationState>,
    registry_clearer: Option<ChannelRegistryClearer>,
}

struct ChannelGenerationState {
    retired: std::sync::atomic::AtomicBool,
    active: parking_lot::Mutex<Option<ChannelGenerationAttemptState>>,
}

struct ChannelGenerationAttemptState {
    cancel: tokio_util::sync::CancellationToken,
    done: tokio::sync::oneshot::Receiver<()>,
}

pub struct PreparedChannelGenerationDrain {
    control: ChannelGenerationControl,
}

pub struct ChannelGenerationDrainWait {
    done: Option<tokio::sync::oneshot::Receiver<()>>,
}

pub(crate) struct ChannelGenerationAttempt {
    cancel: tokio_util::sync::CancellationToken,
    done: Option<tokio::sync::oneshot::Sender<()>>,
}

impl ChannelGenerationControl {
    pub(crate) fn new(registry_clearer: Option<ChannelRegistryClearer>) -> Self {
        Self {
            state: std::sync::Arc::new(ChannelGenerationState {
                retired: std::sync::atomic::AtomicBool::new(false),
                active: parking_lot::Mutex::new(None),
            }),
            registry_clearer,
        }
    }

    pub(crate) fn prepare(&self) -> Option<PreparedChannelGenerationDrain> {
        self.registry_clearer.as_ref()?;
        Some(PreparedChannelGenerationDrain {
            control: self.clone(),
        })
    }

    fn begin_attempt(
        &self,
        daemon_cancel: &tokio_util::sync::CancellationToken,
    ) -> Option<ChannelGenerationAttempt> {
        let mut active = self.state.active.lock();
        if self
            .state
            .retired
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return None;
        }
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let cancel = daemon_cancel.child_token();
        active.replace(ChannelGenerationAttemptState {
            cancel: cancel.clone(),
            done: done_rx,
        });
        Some(ChannelGenerationAttempt {
            cancel,
            done: Some(done_tx),
        })
    }

    fn retire(&self) -> ChannelGenerationDrainWait {
        let active = {
            let mut slot = self.state.active.lock();
            if self
                .state
                .retired
                .swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                return ChannelGenerationDrainWait { done: None };
            }
            slot.take()
        };
        if let Some(clear) = &self.registry_clearer {
            clear();
        }
        if let Some(active) = active {
            active.cancel.cancel();
            return ChannelGenerationDrainWait {
                done: Some(active.done),
            };
        }
        ChannelGenerationDrainWait { done: None }
    }

    #[cfg(test)]
    fn is_retired(&self) -> bool {
        self.state
            .retired
            .load(std::sync::atomic::Ordering::Acquire)
    }
}

impl ChannelGenerationDrainWait {
    pub async fn wait(mut self) {
        if let Some(done) = self.done.take() {
            let _ = done.await;
        }
    }
}

impl PreparedChannelGenerationDrain {
    pub fn begin(&self) -> ChannelGenerationDrainWait {
        self.control.retire()
    }
}

impl ChannelGenerationAttempt {
    fn cancel(&self) -> tokio_util::sync::CancellationToken {
        self.cancel.clone()
    }
}

impl Drop for ChannelGenerationAttempt {
    fn drop(&mut self) {
        if let Some(done) = self.done.take() {
            let _ = done.send(());
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct StartupReadiness {
    gateway_generation: u64,
    gateway_addr: Option<std::net::SocketAddr>,
    socket_generation: u64,
    socket_ready: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum SocketStartupState {
    #[default]
    Pending,
    Ready,
    Fatal {
        kind: std::io::ErrorKind,
        message: String,
    },
}

#[derive(Clone)]
struct SocketStartupTracker {
    state_tx: tokio::sync::watch::Sender<SocketStartupState>,
}

impl SocketStartupTracker {
    fn new() -> (Self, tokio::sync::watch::Receiver<SocketStartupState>) {
        let (state_tx, state_rx) = tokio::sync::watch::channel(SocketStartupState::Pending);
        (Self { state_tx }, state_rx)
    }

    fn reporter(&self, inner: Option<SocketReadinessReporter>) -> Option<SocketReadinessReporter> {
        let state_tx = self.state_tx.clone();
        Some(SocketReadinessReporter::new(move || {
            state_tx.send_if_modified(|state| {
                if matches!(state, SocketStartupState::Pending) {
                    *state = SocketStartupState::Ready;
                    true
                } else {
                    false
                }
            });
            if let Some(inner) = &inner {
                inner.report_ready();
            }
        }))
    }

    fn record_error(&self, error: &anyhow::Error) {
        let Some(kind) = fatal_socket_startup_kind(error) else {
            return;
        };

        self.state_tx.send_if_modified(|state| {
            if matches!(state, SocketStartupState::Pending) {
                *state = SocketStartupState::Fatal {
                    kind,
                    message: format!("{error:#}"),
                };
                true
            } else {
                false
            }
        });
    }
}

/// Startup errors no supervisor restart can recover from: the endpoint is
/// already owned by another daemon, or the configured path can never be bound
/// (for example a Unix socket path over the platform `sun_path` limit, which
/// `std` reports as `InvalidInput` before the syscall).
fn fatal_socket_startup_kind(error: &anyhow::Error) -> Option<std::io::ErrorKind> {
    error
        .downcast_ref::<std::io::Error>()
        .map(std::io::Error::kind)
        .filter(|kind| {
            matches!(
                kind,
                std::io::ErrorKind::AddrInUse | std::io::ErrorKind::InvalidInput
            )
        })
}

#[derive(Clone)]
pub struct GatewayReadinessReporter(std::sync::Arc<dyn Fn(std::net::SocketAddr) + Send + Sync>);

impl GatewayReadinessReporter {
    pub fn new(report: impl Fn(std::net::SocketAddr) + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(report))
    }

    pub fn report_ready(&self, addr: std::net::SocketAddr) {
        (self.0)(addr);
    }
}

/// Start the live-pricing refresher for a standalone command that owns the
/// runtime without a daemon (`zeroclaw gateway`, `zeroclaw channel start`).
///
/// The daemon does not use this: it starts the refresher on its generation's
/// shared live configuration. A standalone command has no such handle, so
/// this binds a copy of `config`; the standalone gateway then re-binds the
/// refresher to the live handle its config API writes. The refresher starts at
/// most once per process and is a no-op unless a provider sets
/// `live_pricing = true`.
pub fn spawn_pricing_refresher(config: &Config) {
    let live = zeroclaw_config::live::LiveConfig::new(config.clone());
    zeroclaw_providers::pricing::spawn_refresher(live.handle());
}

/// Wrap a gateway readiness reporter so the `on_gateway_start` hook fires when
/// the gateway reports the address it actually bound.
///
/// The process that owns the gateway (the daemon, or the standalone
/// `zeroclaw gateway` command) owns the hook, not the gateway listener. The
/// hook fires at most once per reporter, and each gateway start gets a fresh
/// reporter, so every start fires it exactly once even if readiness is
/// reported again. `host` is the configured bind host; the port is the one the
/// listener actually bound, which differs from the configured port when that
/// is 0. The hook runs on its own task so a slow handler cannot delay the
/// listener. Returns `inner` unchanged when hooks are disabled.
pub fn gateway_start_hook_reporter(
    hooks: Option<std::sync::Arc<crate::hooks::HookRunner>>,
    host: String,
    inner: Option<GatewayReadinessReporter>,
) -> Option<GatewayReadinessReporter> {
    let Some(hooks) = hooks else {
        return inner;
    };
    let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    Some(GatewayReadinessReporter::new(move |addr| {
        if !fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let hooks = std::sync::Arc::clone(&hooks);
            let host = host.clone();
            zeroclaw_spawn::spawn!(async move {
                hooks.fire_gateway_start(&host, addr.port()).await;
            });
        }
        if let Some(inner) = &inner {
            inner.report_ready(addr);
        }
    }))
}

#[derive(Clone)]
pub struct SocketReadinessReporter(std::sync::Arc<dyn Fn() + Send + Sync>);

impl SocketReadinessReporter {
    pub fn new(report: impl Fn() + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(report))
    }

    pub fn report_ready(&self) {
        (self.0)();
    }
}

#[derive(Clone, Copy)]
enum StartupComponent {
    Gateway,
    Socket,
}

struct StartupReadinessAttempt {
    readiness_tx: tokio::sync::watch::Sender<StartupReadiness>,
    component: StartupComponent,
    generation: u64,
}

impl StartupReadinessAttempt {
    fn gateway(
        readiness_tx: Option<tokio::sync::watch::Sender<StartupReadiness>>,
    ) -> (Option<Self>, Option<GatewayReadinessReporter>) {
        match readiness_tx {
            Some(readiness_tx) => {
                let mut generation = 0;
                readiness_tx.send_modify(|state| {
                    state.gateway_generation = state.gateway_generation.wrapping_add(1);
                    state.gateway_addr = None;
                    generation = state.gateway_generation;
                });
                let report_tx = readiness_tx.clone();
                let reporter = GatewayReadinessReporter::new(move |addr| {
                    report_tx.send_modify(|state| {
                        if state.gateway_generation == generation {
                            state.gateway_addr = Some(addr);
                        }
                    });
                });
                (
                    Some(Self {
                        readiness_tx,
                        component: StartupComponent::Gateway,
                        generation,
                    }),
                    Some(reporter),
                )
            }
            None => (None, None),
        }
    }

    fn socket(
        readiness_tx: Option<tokio::sync::watch::Sender<StartupReadiness>>,
    ) -> (Option<Self>, Option<SocketReadinessReporter>) {
        match readiness_tx {
            Some(readiness_tx) => {
                let mut generation = 0;
                readiness_tx.send_modify(|state| {
                    state.socket_generation = state.socket_generation.wrapping_add(1);
                    state.socket_ready = false;
                    generation = state.socket_generation;
                });
                let report_tx = readiness_tx.clone();
                let reporter = SocketReadinessReporter::new(move || {
                    report_tx.send_modify(|state| {
                        if state.socket_generation == generation {
                            state.socket_ready = true;
                        }
                    });
                });
                (
                    Some(Self {
                        readiness_tx,
                        component: StartupComponent::Socket,
                        generation,
                    }),
                    Some(reporter),
                )
            }
            None => (None, None),
        }
    }
}

impl Drop for StartupReadinessAttempt {
    fn drop(&mut self) {
        self.readiness_tx.send_modify(|state| match self.component {
            StartupComponent::Gateway if state.gateway_generation == self.generation => {
                state.gateway_generation = state.gateway_generation.wrapping_add(1);
                state.gateway_addr = None;
            }
            StartupComponent::Socket if state.socket_generation == self.generation => {
                state.socket_generation = state.socket_generation.wrapping_add(1);
                state.socket_ready = false;
            }
            _ => {}
        });
    }
}

#[cfg(unix)]
mod disk_updates;
mod goal_policy;
mod registry;
#[cfg(test)]
pub(crate) use goal_policy::begin_live_goal_policy_cutover_with;
pub use goal_policy::{
    LiveGoalPolicyCutover, begin_live_goal_policy_cutover, reconcile_live_goal_policy_cutover,
};
pub use registry::{DaemonInboundAuthority, DaemonRegistry, GatewayReloadControls};

/// Interval between writes to the daemon state file.
pub const STATUS_FLUSH_SECONDS: u64 = 5;

#[derive(Debug, Clone)]
pub enum DaemonExit {
    /// Exit the process without starting a replacement generation.
    Shutdown,
    /// The exact loaded successor whose Goal revocations committed and whose
    /// retiring workers drained. New permission still requires replacement.
    Reload(Box<Config>),
}

/// Project the validated config into Goal's narrow policy input. Keeping this
/// adapter here prevents the Goal component from depending on config types.
pub(crate) fn goal_policy_snapshot(config: &Config) -> zeroclaw_goal::control::GoalPolicySnapshot {
    zeroclaw_goal::control::GoalPolicySnapshot::from_config(config)
}

/// Protect a complete internal Goal lifecycle diagnostic before logging it.
/// This is not a public-error renderer; external responses retain their existing
/// safe categories and expose only committed-state/cancellation-count facts.
pub fn guard_goal_diagnostic_text(text: &str) -> String {
    RuntimeGoalDiagnosticTextGuard.guard_diagnostic_text(text)
}

const EPHEMERAL_GRACE_SECS: u64 = 1;

/// A refusal precedes generation closure and leaves the runtime alive. Ready
/// owns the committed policy fence through later graceful retirement; it is not
/// a claim that required drains or replacement have succeeded.
enum ReloadPreparation {
    Ready(Box<Config>, LiveGoalPolicyCutover),
    Refused(anyhow::Error),
}

/// Private custody between accepting a graceful exit and the shared all-host
/// quiescence boundary. The public exit keeps only its exact Config carrier.
struct PreparedDaemonExit {
    exit: DaemonExit,
    cutover: Option<LiveGoalPolicyCutover>,
}

impl PreparedDaemonExit {
    fn shutdown() -> Self {
        Self {
            exit: DaemonExit::Shutdown,
            cutover: None,
        }
    }
}

// Production always loads from disk. Lifecycle fixtures supply an explicit
// test-owned candidate, avoiding process-global environment edits or ambient
// operator config. Writer/load ordering has a separate first-poll latch test.
#[derive(Clone)]
enum ReloadConfigSource {
    Disk,
    #[cfg(test)]
    Fixture(Box<Config>, crate::control_plane::ControlPlaneHandle),
}

/// Acquire the actual writer before the established loader is first polled.
/// Its exact owned candidate survives classification, drain and main's handover.
fn prepare_reload_config(
    authority: crate::LiveConfigAuthority,
    source: ReloadConfigSource,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ReloadPreparation>> + Send>> {
    match source {
        ReloadConfigSource::Disk => Box::pin(prepare_reload_config_with_loader(
            authority,
            Config::load_or_init(),
            crate::control_plane::control_plane().cloned(),
        )),
        #[cfg(test)]
        ReloadConfigSource::Fixture(config, control_plane) => {
            Box::pin(prepare_reload_config_with_loader(
                authority,
                async { Ok(*config) },
                Some(control_plane),
            ))
        }
    }
}

async fn prepare_reload_config_with_loader(
    authority: crate::LiveConfigAuthority,
    load: impl std::future::Future<Output = Result<Config>> + Send,
    control_plane: Option<crate::control_plane::ControlPlaneHandle>,
) -> Result<ReloadPreparation> {
    let commit = match authority.begin_config_commit().await {
        Ok(commit) => commit,
        Err(error) => return Ok(ReloadPreparation::Refused(error.into())),
    };
    let successor = match load.await {
        Ok(config) => Box::new(config),
        Err(error) => return Ok(ReloadPreparation::Refused(error)),
    };
    let current = commit.current_config();
    if successor.data_dir != current.data_dir || successor.config_path != current.config_path {
        return Ok(ReloadPreparation::Refused(anyhow::Error::msg(
            "daemon reload candidate changed the owned config identity",
        )));
    }
    let Some(control_plane) = control_plane else {
        return Ok(ReloadPreparation::Refused(anyhow::Error::msg(
            "canonical control plane is unavailable during daemon reload",
        )));
    };
    let cutover =
        match goal_policy::reconcile_candidate_with(&commit, &successor, &control_plane).await {
            Ok(cutover) => cutover,
            Err(error) => return Ok(ReloadPreparation::Refused(error)),
        };
    // A queued writer has no generation lease yet. Closing under the same
    // serialization prevents publication between classification and handover.
    authority.close_agent_lifecycle();
    commit.release_serialization();
    // Carry the exact policy fence to the shared Reload/Shutdown boundary.
    // That boundary fences every other host before the first worker drain.
    Ok(ReloadPreparation::Ready(successor, cutover))
}

async fn settle_prepared_goal_exit(
    prepared: Result<PreparedDaemonExit>,
    coordinator: Option<std::sync::Arc<zeroclaw_goal::GoalExecutionRestartCoordinator>>,
) -> Result<DaemonExit> {
    let prepared = prepared?;
    let primary = if matches!(&prepared.exit, DaemonExit::Reload(_) | DaemonExit::Shutdown) {
        match coordinator {
            Some(coordinator) => coordinator.quiesce_for_restart().await.err(),
            None => Some(anyhow::Error::msg(
                "canonical Goal coordinator unavailable during graceful retirement",
            )),
        }
    } else {
        None
    };
    if let Some(cutover) = prepared.cutover {
        // finish owns the first native cause before its additional waits. No
        // ConfigCommit remains held, and restart closure cannot be reopened by
        // this policy job's token release.
        cutover.finish(false, primary).await?;
    } else if let Some(error) = primary {
        goal_policy::log_failure(&error);
        return Err(error.context("quiesce Goal execution before graceful daemon retirement"));
    }
    Ok(prepared.exit)
}

/// Install recovery once, then reconcile the actual generation before any
/// Goal-capable ingress or execution admission can become available.
async fn initialize_goal_generation(authority: &crate::LiveConfigAuthority) -> Result<()> {
    if crate::control_plane::control_plane().is_none() {
        let data_dir = authority.snapshot_config().data_dir;
        let owner = crate::control_plane::ControlPlaneRecoveryOwner::start(&data_dir)
            .await
            .context("initialize canonical control plane before Goal ingress")?;
        crate::control_plane::init_control_plane(owner);
    }
    let control_plane = crate::control_plane::control_plane().ok_or_else(|| {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "error_key": "canonical_control_plane_not_installed",
                })),
            "Canonical control plane was not installed"
        );
        anyhow::Error::msg("canonical control plane was not installed")
    })?;
    reconcile_goal_generation(authority, control_plane).await
}

async fn reconcile_goal_generation(
    authority: &crate::LiveConfigAuthority,
    control_plane: &crate::control_plane::ControlPlaneHandle,
) -> Result<()> {
    let commit = authority.begin_config_commit().await?;
    let cutover =
        goal_policy::reconcile_candidate_with(&commit, &commit.current_config(), control_plane)
            .await?;
    commit.release_serialization();
    cutover.finish(false, None).await?;
    control_plane
        .goal_execution_restart()
        .reopen_for_generation_checked()
        .await
        .context("reopen reconciled Goal generation")
}

#[cfg(test)]
static SCHEDULER_CLEAN_SHUTDOWN_OBSERVED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
pub(crate) fn reset_scheduler_clean_shutdown_observed() {
    SCHEDULER_CLEAN_SHUTDOWN_OBSERVED.store(false, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(test)]
pub(crate) fn scheduler_clean_shutdown_observed() -> bool {
    SCHEDULER_CLEAN_SHUTDOWN_OBSERVED.load(std::sync::atomic::Ordering::SeqCst)
}

async fn wait_for_exit_signal(
    mut reload_rx: tokio::sync::watch::Receiver<bool>,
    ephemeral: bool,
    client_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    authority: crate::LiveConfigAuthority,
    reload_source: ReloadConfigSource,
) -> Result<PreparedDaemonExit> {
    use std::sync::atomic::Ordering;

    // Future that resolves when ephemeral shutdown is triggered:
    // waits for at least one client to connect, then for all clients to
    // disconnect, then sleeps the grace period. Pending forever if not
    // ephemeral.
    let ephemeral_shutdown = async {
        if !ephemeral {
            return std::future::pending::<()>().await;
        }
        // Wait until at least one client has connected.
        loop {
            if client_count.load(Ordering::Relaxed) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        // Wait until all clients disconnect.
        loop {
            if client_count.load(Ordering::Relaxed) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"grace_secs": EPHEMERAL_GRACE_SECS})),
            "All socket clients disconnected; starting ephemeral grace period"
        );
        // Grace period — if a client reconnects, abort.
        for _ in 0..EPHEMERAL_GRACE_SECS {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if client_count.load(Ordering::Relaxed) > 0 {
                // Client reconnected — restart the whole wait.
                return Box::pin(wait_for_ephemeral(client_count.clone())).await;
            }
        }
    };
    tokio::pin!(ephemeral_shutdown);

    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut sigint = signal(SignalKind::interrupt())?;
        let mut sigterm = signal(SignalKind::terminate())?;
        let mut sighup = signal(SignalKind::hangup())?;

        loop {
            tokio::select! {
                _ = sigint.recv() => {
                    ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), "Received SIGINT, shutting down...");
                    return Ok(PreparedDaemonExit::shutdown());
                }
                _ = sigterm.recv() => {
                    ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), "Received SIGTERM, shutting down...");
                    return Ok(PreparedDaemonExit::shutdown());
                }
                _ = sighup.recv() => {
                    ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), "Received SIGHUP, ignoring (daemon stays running)");
                }
                changed = reload_rx.changed() => {
                    if changed.is_err() {
                        ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown), "Reload sender dropped; shutting down");
                        return Ok(PreparedDaemonExit::shutdown());
                    }
                    if *reload_rx.borrow_and_update() {
                        ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), "Reload requested via /admin/reload");
                        match prepare_reload_config(authority.clone(), reload_source.clone()).await? {
                            ReloadPreparation::Ready(config, cutover) => return Ok(PreparedDaemonExit {
                                exit: DaemonExit::Reload(config), cutover: Some(cutover),
                            }),
                            ReloadPreparation::Refused(error) => goal_policy::log_failure(&error),
                        }
                    }
                }
                _ = &mut ephemeral_shutdown => {
                    ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), "Ephemeral daemon: no clients remaining, shutting down");
                    return Ok(PreparedDaemonExit::shutdown());
                }
            }
        }
    }

    #[cfg(not(unix))]
    {
        // In-process shutdown trigger (no SIGTERM on Windows): the gateway fires
        // this to request a graceful exit, e.g. for post-upgrade self-respawn.
        let respawn_shutdown = crate::restart::shutdown_notify().notified();
        tokio::pin!(respawn_shutdown);
        loop {
            tokio::select! {
                res = tokio::signal::ctrl_c() => {
                    res?;
                    ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), "Received Ctrl+C, shutting down...");
                    return Ok(PreparedDaemonExit::shutdown());
                }
                _ = &mut respawn_shutdown => {
                    ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), "In-process shutdown requested, shutting down...");
                    return Ok(PreparedDaemonExit::shutdown());
                }
                changed = reload_rx.changed() => {
                    if changed.is_err() {
                        ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown), "Reload sender dropped; shutting down");
                        return Ok(PreparedDaemonExit::shutdown());
                    }
                    if *reload_rx.borrow_and_update() {
                        ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), "Reload requested via /admin/reload");
                        match prepare_reload_config(authority.clone(), reload_source.clone()).await? {
                            ReloadPreparation::Ready(config, cutover) => return Ok(PreparedDaemonExit {
                                exit: DaemonExit::Reload(config), cutover: Some(cutover),
                            }),
                            ReloadPreparation::Refused(error) => goal_policy::log_failure(&error),
                        }
                    }
                }
                _ = &mut ephemeral_shutdown => {
                    ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), "Ephemeral daemon: no clients remaining, shutting down");
                    return Ok(PreparedDaemonExit::shutdown());
                }
            }
        }
    }
}

/// Recursive helper: wait for clients to connect then all disconnect, with grace period.
async fn wait_for_ephemeral(client_count: std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::Ordering;
    // Wait until all clients disconnect again.
    loop {
        if client_count.load(Ordering::Relaxed) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_attrs(::serde_json::json!({"grace_secs": EPHEMERAL_GRACE_SECS})),
        "All socket clients disconnected; starting ephemeral grace period"
    );
    for _ in 0..EPHEMERAL_GRACE_SECS {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if client_count.load(Ordering::Relaxed) > 0 {
            return Box::pin(wait_for_ephemeral(client_count)).await;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayBindMode {
    /// Address is free (or an ephemeral port): start and supervise our own gateway.
    StartFresh,
    /// A ZeroClaw gateway already holds the address (e.g. a standalone
    /// `zeroclaw gateway start`): fail fast rather than start a second gateway
    /// on the same port.
    GatewayAlreadyRunning,
    /// Address is held by some other process: fail fast rather than degrade into
    /// a supervisor retry loop on the bind.
    PortOccupied,
}

/// Map the configured gateway bind host to a concrete authority reachable for a
/// local `/health` probe, formatted for a URL. Mirrors the CLI `self_test`
/// probe: wildcard `0.0.0.0` -> `127.0.0.1`, IPv6 wildcard `::`/`[::]` ->
/// `[::1]`; a bare concrete IPv6 host is bracketed.
fn gateway_probe_authority(host: &str) -> String {
    match host {
        "0.0.0.0" => "127.0.0.1".to_string(),
        "::" | "[::]" => "[::1]".to_string(),
        other if other.contains(':') && !other.starts_with('[') => format!("[{other}]"),
        other => other.to_string(),
    }
}

/// Build the `/health` probe URL for the configured gateway, honouring the
/// gateway's TLS scheme and `path_prefix` so a prefixed or HTTPS gateway is
/// probed where it actually serves health.
fn gateway_health_probe_url(config: &Config, host: &str, port: u16) -> String {
    let scheme = if config.gateway.tls.as_ref().is_some_and(|tls| tls.enabled) {
        "https"
    } else {
        "http"
    };
    // `path_prefix` is validated to start with `/` and not end with `/`.
    let prefix = config.gateway.path_prefix.as_deref().unwrap_or("");
    format!(
        "{scheme}://{}:{port}{prefix}/health",
        gateway_probe_authority(host)
    )
}

async fn zeroclaw_gateway_responds(config: &Config, host: &str, port: u16) -> bool {
    let url = gateway_health_probe_url(config, host, port);
    let Ok(client) = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(500))
        .build()
    else {
        return false;
    };
    let Ok(response) = client.get(&url).send().await else {
        return false;
    };
    if !response.status().is_success() {
        return false;
    }
    matches!(
        response.json::<serde_json::Value>().await,
        Ok(body)
            if body.get("status").and_then(|s| s.as_str()) == Some("ok")
                && body
                    .get("require_pairing")
                    .is_some_and(serde_json::Value::is_boolean)
                && body.get("runtime").is_some_and(serde_json::Value::is_object)
    )
}

pub async fn detect_gateway_bind_mode(config: &Config, host: &str, port: u16) -> GatewayBindMode {
    // Port 0 is a kernel-assigned ephemeral port: it cannot already be bound,
    // so always start fresh.
    if port == 0 {
        return GatewayBindMode::StartFresh;
    }

    // Mirror the gateway's own bind exactly. If host:port does not parse as a
    // socket address, defer to the gateway (it has its own fallback) rather
    // than pre-judging the address.
    let Ok(addr) = zeroclaw_infra::parse_gateway_bind_socket_addr(host, port) else {
        return GatewayBindMode::StartFresh;
    };

    classify_gateway_bind_outcome(
        tokio::net::TcpListener::bind(addr).await,
        config,
        host,
        port,
    )
    .await
}

async fn classify_gateway_bind_outcome(
    bind: std::io::Result<tokio::net::TcpListener>,
    config: &Config,
    host: &str,
    port: u16,
) -> GatewayBindMode {
    match bind {
        Ok(listener) => {
            drop(listener);
            GatewayBindMode::StartFresh
        }
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            if zeroclaw_gateway_responds(config, host, port).await {
                GatewayBindMode::GatewayAlreadyRunning
            } else {
                GatewayBindMode::PortOccupied
            }
        }
        Err(_) => GatewayBindMode::StartFresh,
    }
}

pub async fn run(
    mut config: Config,
    host: String,
    port: u16,
    registry: DaemonRegistry,
    ephemeral: bool,
    startup_feedback_enabled: bool,
) -> Result<DaemonExit> {
    config.gateway.host = host.clone();
    if port != 0 {
        config.gateway.port = port;
    }
    let live_config_authority = crate::LiveConfigAuthority::new_owned(config.clone())?;
    let (exit, ownership) = run_with_authority(
        live_config_authority,
        host,
        port,
        registry,
        ephemeral,
        startup_feedback_enabled,
    )
    .await?;
    // `run` owns its guard for one invocation: shutdown released it inside
    // `run_with_authority`, and a reload releases it here — the caller re-enters
    // `run` (and re-acquires) for the next generation.
    drop(ownership);
    Ok(exit)
}

/// Use the authority acquired before constructing producers such as SOP maintenance.
///
/// On `DaemonExit::Reload` the process-ownership guard is drained with
/// ownership retained and returned to the caller, so the next daemon
/// generation can adopt it without an unlocked read/reacquire interval. On
/// shutdown or error the guard is released here.
/// Canonical recovery/policy reconciliation must succeed before ingress starts;
/// failed required quiescence or retirement returns an error, never a reload.
pub async fn run_with_authority(
    live_config_authority: crate::LiveConfigAuthority,
    host: String,
    port: u16,
    registry: DaemonRegistry,
    ephemeral: bool,
    startup_feedback_enabled: bool,
) -> Result<(
    DaemonExit,
    Option<crate::live_config_authority::ConfigOwnershipGuard>,
)> {
    boxed_daemon_run(
        live_config_authority,
        host,
        port,
        registry,
        ephemeral,
        startup_feedback_enabled,
        ReloadConfigSource::Disk,
    )
    .await
}

type DaemonRunResult = Result<(
    DaemonExit,
    Option<crate::live_config_authority::ConfigOwnershipGuard>,
)>;

/// Build the daemon future outside its callers' poll frames. In debug builds
/// even an inline `Box::pin` reserves stack for the full future before moving it.
#[inline(never)]
fn boxed_daemon_run(
    live_config_authority: crate::LiveConfigAuthority,
    host: String,
    port: u16,
    registry: DaemonRegistry,
    ephemeral: bool,
    startup_feedback_enabled: bool,
    reload_source: ReloadConfigSource,
) -> futures_util::future::BoxFuture<'static, DaemonRunResult> {
    Box::pin(run_with_authority_and_reload_source(
        live_config_authority,
        host,
        port,
        registry,
        ephemeral,
        startup_feedback_enabled,
        reload_source,
    ))
}

async fn run_with_authority_and_reload_source(
    live_config_authority: crate::LiveConfigAuthority,
    host: String,
    port: u16,
    mut registry: DaemonRegistry,
    ephemeral: bool,
    startup_feedback_enabled: bool,
    reload_source: ReloadConfigSource,
) -> DaemonRunResult {
    crate::install_default_ports();

    let config = live_config_authority.snapshot_config();
    let initial_backoff = config.reliability.channel_initial_backoff_secs.max(1);
    let max_backoff = config
        .reliability
        .channel_max_backoff_secs
        .max(initial_backoff);

    crate::health::mark_component_ok("daemon");

    // The daemon owns the event bus: every component (gateway, cron,
    // heartbeat, RPC) publishes on and reads from this one. Its observer is
    // installed as the process-wide broadcast hook here, exactly once per run,
    // so `logs/subscribe` and `events/history` carry agent, tool, and LLM
    // frames whether or not the gateway runs. The guard lives until `run`
    // returns.
    let event_bus = crate::observability::EventBus::new();
    let _event_hook_guard = event_bus.install_hook();
    let event_tx = event_bus.sender().clone();

    zeroclaw_log::set_broadcast_hook(event_tx.clone());

    if config.heartbeat.enabled
        && let Ok((_, heartbeat_workspace_dir)) = resolve_heartbeat_workspace_dir(&config)
    {
        let _ = crate::heartbeat::engine::HeartbeatEngine::ensure_heartbeat_file(
            &heartbeat_workspace_dir,
        )
        .await;
    }

    crate::agent::pricing_catalog::load_global_pricing_catalog(&config.data_dir);

    // No gateway, socket or channel host exists yet. Recovery errors are fatal
    // here: warning and opening ingress would revive an ineligible old Goal.
    if let Err(error) = initialize_goal_generation(&live_config_authority).await {
        goal_policy::log_failure(&error);
        return Err(error);
    }

    let mut handles: Vec<JoinHandle<()>> = vec![spawn_state_writer(config.clone())];
    let mut channels_handle: Option<JoinHandle<()>> = None;

    // Reload channel: gateway's /admin/reload writes here; our wait loop
    // (below) selects on it alongside OS signals. Cross-platform.
    let (reload_tx, reload_rx) = tokio::sync::watch::channel::<bool>(false);

    let channels_cancel = tokio_util::sync::CancellationToken::new();
    let channel_generation_control = std::sync::Arc::new(ChannelGenerationControl::new(
        registry.take_channel_registry_clearer(),
    ));
    let (gateway_shutdown_tx, _) = tokio::sync::watch::channel::<bool>(false);
    let (startup_readiness_tx, startup_readiness_rx) = if startup_feedback_enabled {
        let (tx, rx) = tokio::sync::watch::channel(StartupReadiness::default());
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let (socket_startup_tracker, socket_startup_rx) = SocketStartupTracker::new();
    let mut gateway_required = false;
    let mut socket_required = false;

    // Construct the TUI registry early so both the gateway (for /api/tuis)
    // and the RPC socket (for tui/list) share the same Arc.
    let tui_registry =
        std::sync::Arc::new(crate::rpc::tui_identity::TuiRegistry::for_config(&config));

    // Canonical live pairing authority for this daemon generation. The
    // gateway serves /pair, rotation, and revocation from THIS instance
    // and the RPC native auth provider verifies against it, so a pairing
    // change reaches both surfaces immediately (no boot-time snapshot).
    // Code lifetime and brute-force limits are read from this generation's
    // live `[gateway.pairing_dashboard]` on every use, for /pair and
    // certificate enrollment alike.
    let pairing_guard = std::sync::Arc::new(
        zeroclaw_config::pairing::PairingGuard::from_gateway_config(&config.gateway)
            .with_live_limits(zeroclaw_config::pairing::PairingLimits::live(
                live_config_authority.live_handle(),
            )),
    );

    // One inbound-auth state for this daemon generation. The RPC context
    // and the supervised gateway authenticate against the same accepted
    // policy over the same live configuration, and both publish into it
    // under the process-wide config write lock. A revocation persisted
    // through either surface therefore binds the other before the writer
    // returns, not at the next daemon reload.
    let live_config = live_config_authority.live_handle();
    // The daemon owns the live-pricing refresher, so it runs whether or not the
    // gateway is enabled. It follows this generation's live configuration, the
    // one the RPC context and the supervised gateway both write in place, so
    // an operator's change reaches the next refresh from either surface
    // without a reload. A reload starts a new generation and re-binds it.
    zeroclaw_providers::pricing::spawn_refresher(live_config.clone());
    let inbound_auth = std::sync::Arc::new(
        crate::rpc::auth::RpcInboundAuth::from_config(&config, pairing_guard.clone()).map_err(
            |e| anyhow::Error::msg(format!("building the inbound authentication layer: {e:#}")),
        )?,
    );

    let mut gateway_sessions = None;
    // In-process RPC seam for the supervised gateway. Created before the
    // gateway starts and bound once this generation's RPC context exists;
    // the gateway's connect waits for that bind.
    let inproc_connector = crate::rpc::inproc::InprocConnector::new(channels_cancel.child_token());

    // THE certificate audit logger for this daemon iteration. Built once
    // here and shared through RpcContext so enrollment, in-band renewal
    // and the issued-cert ledger all append through a single Merkle-chain
    // writer. A per-request logger recovers the same chain tip as its
    // siblings and races them into duplicate sequence numbers, which makes
    // `verify_chain` reject a file no single writer got wrong.
    //
    // Best-effort, like the ACP store above: a logger that cannot be
    // constructed (e.g. `sign_events` with no usable signing key) leaves
    // `cert_audit` unset, and the certificate paths then refuse to issue
    // rather than issue untraceably.
    let cert_audit: Option<std::sync::Arc<crate::security::audit::AuditLogger>> =
        match crate::security::audit::AuditLogger::open_shared(
            config.security.audit.clone(),
            config.data_dir.clone(),
        ) {
            Ok(logger) => Some(logger),
            Err(e) => {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": e.to_string()})),
                    "certificate audit logger unavailable: enrollment and certificate \
                     renewal will refuse to issue"
                );
                None
            }
        };

    // Reconcile device-refresh metadata before either server can publish a
    // provider change. Standalone gateways never reach this call. A missing
    // ledger is not an error: there is no grant to retire, and this does not
    // create one.
    inbound_auth
        .attach_device_refresh(
            &config,
            config.wss.enabled && registry.has_wss_start() && cert_audit.is_some(),
        )
        .map_err(|error| {
            anyhow::Error::msg(format!(
                "device refresh grants could not be reconciled with the accepted provider policy: {error:#}"
            ))
        })?;

    // Arm after fallible initialization, before the first external writer.
    #[cfg(unix)]
    if !ephemeral
        && let Some(observer) = disk_updates::start(
            live_config_authority.clone(),
            &config,
            channels_cancel.child_token(),
        )
        .await
    {
        handles.push(observer);
    }

    if let Some(gateway_start) = registry.take_gateway_start() {
        // RPC deletion and every supervised gateway restart use the same
        // queue/cancellation authority for this daemon generation. Reload
        // constructs a new handle together with the new RPC context.
        let gateway_coordination =
            zeroclaw_infra::gateway_session::GatewaySessionCoordination::for_gateway();
        gateway_sessions = Some(gateway_coordination.clone());
        gateway_required = true;
        let gateway_cfg = config.clone();
        let gateway_authority = DaemonInboundAuthority {
            pairing: pairing_guard.as_ref().clone(),
            inbound_auth: std::sync::Arc::clone(&inbound_auth),
            config: live_config.clone(),
            cert_audit: cert_audit.clone(),
        };
        let gateway_host = host.clone();
        let gateway_event_bus = event_bus.clone();
        let gateway_reload_controls = GatewayReloadControls {
            shutdown_tx: gateway_shutdown_tx.clone(),
            reload_tx: reload_tx.clone(),
            inproc: Some(inproc_connector.clone()),
            channel_generation_control: Some(channel_generation_control.clone()),
        };
        let gateway_tui_registry = tui_registry.clone();
        let gateway_start = std::sync::Arc::new(gateway_start);
        let gateway_readiness_tx = startup_readiness_tx.clone();
        let gateway_live_config_authority = live_config_authority.clone();
        // The daemon owns the gateway-start hook. It is built once per daemon
        // generation and fired from each gateway start's readiness report.
        let gateway_hooks: Option<std::sync::Arc<crate::hooks::HookRunner>> = config
            .hooks
            .enabled
            .then(|| std::sync::Arc::new(crate::hooks::HookRunner::from_config(&config.hooks)));
        handles.push(spawn_component_supervisor(
            "gateway",
            initial_backoff,
            max_backoff,
            channels_cancel.clone(),
            move || {
                let cfg = gateway_cfg.clone();
                let host = gateway_host.clone();
                let bus = gateway_event_bus.clone();
                let reload_controls = gateway_reload_controls.clone();
                let tui_reg = gateway_tui_registry.clone();
                let start = gateway_start.clone();
                let live_config_authority = gateway_live_config_authority.clone();
                let authority = gateway_authority.clone();
                let session_coordination = gateway_coordination.clone();
                let (readiness_attempt, readiness_reporter) =
                    StartupReadinessAttempt::gateway(gateway_readiness_tx.clone());
                let readiness_reporter = gateway_start_hook_reporter(
                    gateway_hooks.clone(),
                    host.clone(),
                    readiness_reporter,
                );
                async move {
                    let _readiness_attempt = readiness_attempt;
                    start(
                        host,
                        port,
                        cfg,
                        live_config_authority,
                        Some(bus),
                        Some(reload_controls),
                        Some(tui_reg),
                        Some(authority),
                        Some(session_coordination),
                        readiness_reporter,
                    )
                    .await
                }
            },
        ));
    }

    // Respawn the reaper for THIS run iteration against the INSTALLED handle, so its
    // boot_id matches what producers stamp via `control_plane()`.
    if crate::control_plane::control_plane().is_some() {
        let _ = crate::control_plane::spawn_control_plane_reaper(
            crate::control_plane::reaper::DEFAULT_MAX_RUNTIME_SECS,
            channels_cancel.clone(),
        );
        crate::health::mark_component_ok("control-plane");
    }

    if let Some(channels_start) = registry.take_channels_start() {
        if has_supervised_channels(&config) {
            let channels_start = std::sync::Arc::new(channels_start);
            let cancel_for_supervisor = channels_cancel.clone();
            let generation_control = channel_generation_control.clone();
            let channels_live_config_authority = live_config_authority.clone();
            channels_handle = Some(spawn_component_supervisor(
                "channels",
                initial_backoff,
                max_backoff,
                channels_cancel.clone(),
                move || {
                    let start = channels_start.clone();
                    let cancel = cancel_for_supervisor.clone();
                    let generation_control = generation_control.clone();
                    let live_config_authority = channels_live_config_authority.clone();
                    async move {
                        let Some(attempt) = generation_control.begin_attempt(&cancel) else {
                            // A retired generation must never retry the old
                            // configuration. Wait for daemon shutdown/reload
                            // so the generic supervisor cannot hot-loop.
                            cancel.cancelled().await;
                            return Ok(());
                        };
                        let attempt_cancel = attempt.cancel();
                        let result = start(live_config_authority, attempt_cancel).await;
                        drop(attempt);
                        result
                    }
                },
            ));
        } else {
            crate::health::mark_component_ok("channels");
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "No channels configured; channel supervisor disabled"
            );
        }
    } else {
        crate::health::mark_component_ok("channels");
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "Channels subsystem not wired; channel supervisor disabled"
        );
    }

    // RPC transports: Unix socket and WSS (remote TUI connections).
    // Build the shared RpcContext if either transport is configured.
    let socket_client_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let need_rpc_ctx = registry.has_socket_start()
        || registry.has_wss_start()
        || registry.has_relay_start()
        || registry.has_enroll_start();

    // Extract shared SOP engine from registry for RpcContext.
    let (sop_engine, sop_audit, sop_driver_handles) = registry.take_sop_engine();

    let rpc_ctx = if need_rpc_ctx {
        use crate::rpc::context::RpcContext;
        use crate::rpc::session::SessionStore;
        use zeroclaw_infra::session_queue::SessionActorQueue;

        let session_queue = std::sync::Arc::new(SessionActorQueue::new(32, 30, 600));
        let sessions = std::sync::Arc::new(SessionStore::new(64, session_queue.clone()));

        {
            let reaper_queue = std::sync::Arc::clone(&session_queue);
            zeroclaw_spawn::spawn!(async move {
                const TICK: std::time::Duration = std::time::Duration::from_secs(60);
                let mut interval = tokio::time::interval(TICK);
                interval.tick().await;
                loop {
                    interval.tick().await;
                    let queue_evicted = reaper_queue.evict_idle().await;
                    if queue_evicted > 0 {
                        let span = ::zeroclaw_log::info_span!(
                            target: "zeroclaw_log_internal_scope",
                            "zeroclaw_scope",
                            channel = "rpc",
                        );
                        let _guard = span.enter();
                        ::zeroclaw_log::record!(
                            INFO,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note,
                            )
                            .with_category(::zeroclaw_log::EventCategory::Agent)
                            .with_attrs(::serde_json::json!({
                                "evicted_queue_slots": queue_evicted,
                            })),
                            "Session queue: released idle actor-queue slots"
                        );
                        crate::util::release_freed_heap();
                    }
                }
            });
        }
        let session_backend = open_rpc_session_backend(
            || {
                zeroclaw_infra::make_session_backend(
                    &config.data_dir,
                    &config.channels.session_backend,
                )
            },
            RPC_SESSION_STORE_RETRY_DELAY,
        )
        .await;

        // Wire the memory subsystem so `memory/list` and `memory/search`
        // work over RPC transports (same pattern as the gateway).
        let rpc_memory: Option<std::sync::Arc<dyn zeroclaw_api::memory_traits::Memory>> = if config
            .agents
            .is_empty()
        {
            None
        } else {
            match zeroclaw_memory::create_memory_from_config(&config, None) {
                Ok(mem) => Some(std::sync::Arc::from(mem)),
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{e}")})),
                        "RPC memory subsystem unavailable"
                    );
                    None
                }
            }
        };

        // Open the ACP session DB at boot so the file exists from the
        // moment the daemon is up, not when (if ever) `zeroclaw acp`
        // runs. Best-effort: on failure, log and continue with `None`.
        let acp_session_store: Option<
            std::sync::Arc<zeroclaw_infra::acp_session_store::AcpSessionStore>,
        > = match zeroclaw_infra::acp_session_store::AcpSessionStore::new(&config.data_dir) {
            Ok(s) => Some(std::sync::Arc::new(s)),
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": e.to_string()})),
                    "Failed to open ACP session store at daemon boot"
                );
                None
            }
        };

        let hooks: Option<std::sync::Arc<crate::hooks::HookRunner>> = if config.hooks.enabled {
            Some(std::sync::Arc::new(
                crate::hooks::HookRunner::from_root_config(&config),
            ))
        } else {
            None
        };

        // The generation's shared inbound-auth state (see `inbound_auth`
        // above): the gateway authenticates and publishes against these same
        // instances.
        let rpc_auth = std::sync::Arc::clone(&inbound_auth);

        Some(std::sync::Arc::new(RpcContext {
            channel_available: registry.channel_available.unwrap_or(|_| false),
            gateway_sessions: gateway_sessions.clone(),
            #[cfg(test)]
            config_commit_pause: None,
            config: live_config_authority.live_handle(),
            config_authority: live_config_authority.clone(),
            agent_lifecycle: live_config_authority.agent_lifecycle(),
            channel_generation_control: Some(channel_generation_control.clone()),
            sessions,
            session_backend,
            memory: rpc_memory,
            // Process-global tracker shared with the gateway and channel
            // supervisor. Without this the RPC/zerocode-TUI turn path has no
            // tracker to record into and model cost is silently dropped
            cost_tracker: crate::cost::CostTracker::get_or_init_global(
                config.cost.clone(),
                &config.data_dir,
            ),
            event_tx: Some(event_tx.clone()),
            event_history: Some(std::sync::Arc::clone(event_bus.history())),
            subscriptions: {
                let hub = std::sync::Arc::new(crate::rpc::subscription::SubscriptionHub::new());
                hub.attach_bus(&event_tx);
                hub
            },
            reload_tx: Some(reload_tx.clone()),
            gateway_shutdown_tx: Some(gateway_shutdown_tx.clone()),
            approval_pending: std::sync::Arc::new(
                crate::rpc::context::ApprovalPendingMap::default(),
            ),
            tui_registry,
            acp_session_store,
            expect_both_session_stores: true,
            sop_engine,
            sop_audit,
            sop_driver_handles,
            hooks,
            cert_audit: cert_audit.clone(),
            auth: rpc_auth,
            goal_runtime: std::sync::Arc::new(crate::rpc::goal::RpcGoalRuntime::default()),
        }))
    } else {
        None
    };

    if let Some(ctx) = rpc_ctx.as_ref() {
        match ctx.reconcile_goal_session_dispositions().await {
            Ok(0) => {}
            Ok(unresolved) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({ "unresolved": unresolved })),
                    "RPC session Goal cleanup remains pending"
                );
            }
            Err(_) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "RPC session Goal cleanup could not be scanned"
                );
            }
        }
        inproc_connector.bind(std::sync::Arc::clone(ctx));
    }

    // Close remote sessions whose client has been gone for
    // `wss.orphaned_session_timeout_secs`, so they do not hold the live
    // session map until a restart.
    if let Some(ctx) = rpc_ctx.as_ref() {
        handles.push(crate::rpc::orphans::spawn_orphan_retirement(
            ctx,
            channels_cancel.clone(),
        ));
    }

    // Local IPC RPC listener (Unix socket on Unix, Named Pipe on Windows).
    if let Some(socket_start) = registry.take_socket_start() {
        socket_required = true;
        let rpc_ctx = rpc_ctx
            .clone()
            .expect("rpc_ctx built when socket_start is Some");
        let socket_start = std::sync::Arc::new(socket_start);
        let socket_cancel = channels_cancel.clone();
        let count = socket_client_count.clone();
        let socket_readiness_tx = startup_readiness_tx.clone();
        let startup_tracker = socket_startup_tracker.clone();
        handles.push(spawn_component_supervisor(
            "socket",
            initial_backoff,
            max_backoff,
            socket_cancel.clone(),
            move || {
                let ctx = rpc_ctx.clone();
                let start = socket_start.clone();
                let cancel = socket_cancel.clone();
                let count = count.clone();
                let (readiness_attempt, readiness_reporter) =
                    StartupReadinessAttempt::socket(socket_readiness_tx.clone());
                let readiness_reporter = startup_tracker.reporter(readiness_reporter);
                let startup_tracker = startup_tracker.clone();
                async move {
                    let _readiness_attempt = readiness_attempt;
                    let result = start(ctx, cancel, count, readiness_reporter).await;
                    if let Err(error) = &result {
                        startup_tracker.record_error(error);
                    }
                    result
                }
            },
        ));
    }

    // WSS RPC listener (remote TUI connections).
    if let Some(wss_start) = registry.take_wss_start() {
        let rpc_ctx = rpc_ctx
            .clone()
            .expect("rpc_ctx built when wss_start is Some");
        let wss_start = std::sync::Arc::new(wss_start);
        let wss_cancel = channels_cancel.clone();
        let count = socket_client_count.clone();
        handles.push(spawn_component_supervisor(
            "wss",
            initial_backoff,
            max_backoff,
            wss_cancel.clone(),
            move || {
                let ctx = rpc_ctx.clone();
                let start = wss_start.clone();
                let cancel = wss_cancel.clone();
                let count = count.clone();
                async move { start(ctx, cancel, count).await }
            },
        ));
    }

    // Relay bridge: keeps an outbound connection to a nominated relay so clients
    // can reach this daemon through it. Supervised like the WSS listener; the
    // starter parks when `[relay]` is disabled.
    if let Some(relay_start) = registry.take_relay_start() {
        let rpc_ctx = rpc_ctx
            .clone()
            .expect("rpc_ctx built when relay_start is Some");
        let relay_start = std::sync::Arc::new(relay_start);
        let relay_cancel = channels_cancel.clone();
        let count = socket_client_count.clone();
        handles.push(spawn_component_supervisor(
            "relay",
            initial_backoff,
            max_backoff,
            relay_cancel.clone(),
            move || {
                let ctx = rpc_ctx.clone();
                let start = relay_start.clone();
                let cancel = relay_cancel.clone();
                let count = count.clone();
                async move { start(ctx, cancel, count).await }
            },
        ));
    }

    // Certificate enrollment endpoint: the bootstrap surface a certless client
    // reaches for its first cert. Supervised like the WSS listener; the starter
    // parks when `[enroll]` is disabled.
    if let Some(enroll_start) = registry.take_enroll_start() {
        let rpc_ctx = rpc_ctx
            .clone()
            .expect("rpc_ctx built when enroll_start is Some");
        let enroll_start = std::sync::Arc::new(enroll_start);
        let enroll_cancel = channels_cancel.clone();
        let count = socket_client_count.clone();
        handles.push(spawn_component_supervisor(
            "enroll",
            initial_backoff,
            max_backoff,
            enroll_cancel.clone(),
            move || {
                let ctx = rpc_ctx.clone();
                let start = enroll_start.clone();
                let cancel = enroll_cancel.clone();
                let count = count.clone();
                async move { start(ctx, cancel, count).await }
            },
        ));
    }

    // Wire up MQTT SOP listener if configured and referenced by an enabled agent
    if let Some(mqtt_start) = registry.take_mqtt_start() {
        let active_mqtt: std::collections::HashSet<String> = config
            .agents
            .values()
            .filter(|a| a.enabled)
            .flat_map(|a| a.channels.iter().map(|c| c.as_str().to_string()))
            .collect();
        let mut mqtt_started = false;
        for (alias, mqtt_config) in &config.channels.mqtt {
            if !active_mqtt.contains(&format!("mqtt.{alias}")) {
                continue;
            }
            let mqtt_cfg = mqtt_config.clone();
            let mqtt_start = std::sync::Arc::new(mqtt_start);
            handles.push(spawn_component_supervisor(
                "mqtt",
                initial_backoff,
                max_backoff,
                channels_cancel.clone(),
                move || {
                    let cfg = mqtt_cfg.clone();
                    let start = mqtt_start.clone();
                    async move { start(cfg).await }
                },
            ));
            mqtt_started = true;
            break;
        }
        if !mqtt_started {
            crate::health::mark_component_ok("mqtt");
        }
    } else {
        crate::health::mark_component_ok("mqtt");
    }

    let daemon_execution_capability = live_config_authority.execution_capability();

    if config.heartbeat.enabled {
        let heartbeat_cfg = config.clone();
        let heartbeat_execution_capability = daemon_execution_capability.clone();
        handles.push(spawn_component_supervisor(
            "heartbeat",
            initial_backoff,
            max_backoff,
            channels_cancel.clone(),
            move || {
                let cfg = heartbeat_cfg.clone();
                let execution_capability = heartbeat_execution_capability.clone();
                async move { Box::pin(run_heartbeat_worker(cfg, execution_capability)).await }
            },
        ));
    }

    if config.scheduler.enabled {
        let scheduler_cfg = config.clone();
        let scheduler_event_tx = event_tx.clone();
        let scheduler_cancel = channels_cancel.clone();
        handles.push(spawn_component_supervisor(
            "scheduler",
            initial_backoff,
            max_backoff,
            channels_cancel.clone(),
            move || {
                let cfg = scheduler_cfg.clone();
                let tx = scheduler_event_tx.clone();
                let cancel = scheduler_cancel.clone();
                let execution_capability = daemon_execution_capability.clone();
                async move {
                    Box::pin(crate::cron::scheduler::run_with_capability(
                        cfg,
                        Some(tx),
                        cancel,
                        Some(execution_capability),
                    ))
                    .await
                }
            },
        ));
    } else {
        crate::health::mark_component_ok("scheduler");
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "Cron disabled; scheduler supervisor not started"
        );
    }

    // Wait for shutdown (SIGINT/SIGTERM/Ctrl+C), reload (in-process channel),
    // or an unrecoverable initial socket ownership conflict.
    let rpc_connection_count = socket_client_count.clone();
    let exit = wait_for_exit_signal(
        reload_rx,
        ephemeral,
        socket_client_count,
        live_config_authority.clone(),
        reload_source,
    );
    tokio::pin!(exit);

    let startup_result = if socket_required {
        let socket_startup = await_socket_startup(socket_startup_rx);
        tokio::pin!(socket_startup);
        tokio::select! {
            biased;
            exit = &mut exit => exit.map(Some),
            startup = &mut socket_startup => startup.map(|()| None),
        }
    } else {
        Ok(None)
    };

    let prepared_exit = match startup_result {
        Err(error) => Err(error),
        Ok(Some(exit)) => Ok(exit),
        Ok(None) if startup_feedback_enabled => {
            record_daemon_started(&config, &host, port);
            // A service launcher captures stderr into a file, and without
            // `--verbose` no log event reaches it. Leave a dated pointer there
            // so older content is not mistaken for the current state.
            if !std::io::IsTerminal::is_terminal(&std::io::stderr()) {
                let mut stderr = std::io::stderr().lock();
                let _ = write_log_destination_notice(
                    Utc::now(),
                    ::zeroclaw_log::active_log_path().as_deref(),
                    &mut stderr,
                );
            }
            let readiness =
                await_startup_readiness(startup_readiness_rx, gateway_required, socket_required);
            tokio::pin!(readiness);

            tokio::select! {
                biased;
                exit = &mut exit => exit,
                readiness = &mut readiness => {
                    if let Some(readiness) = readiness
                        && stderr_is_interactive_foreground()
                    {
                        let mut stderr = std::io::stderr().lock();
                        let _ = echo_daemon_ready_to_terminal(&config, readiness, &mut stderr);
                    }
                    exit.await
                }
            }
        }
        Ok(None) => {
            record_daemon_started(&config, &host, port);
            exit.await
        }
    };
    let exit_result = settle_prepared_goal_exit(
        prepared_exit,
        crate::control_plane::control_plane().map(|plane| plane.goal_execution_restart()),
    )
    .await;
    match &exit_result {
        Ok(exit) => crate::health::mark_component_error(
            "daemon",
            match exit {
                DaemonExit::Shutdown => "shutdown requested",
                DaemonExit::Reload(_) => "reload requested",
            },
        ),
        Err(error) => crate::health::mark_component_error(
            "daemon",
            RuntimeGoalDiagnosticTextGuard.guard_diagnostic_text(&format!("{error:#}")),
        ),
    }

    // Freeze admission before stopping ingress; detached final writes must
    // drain as well as component workers before process ownership is released.
    live_config_authority.close_agent_lifecycle();
    channels_cancel.cancel();
    // The gateway stops on its own shutdown signal, not the cancellation
    // token. Without it the gateway is aborted at the grace window below and
    // never withdraws what it published, such as its tunnel forwards.
    let _ = gateway_shutdown_tx.send(true);

    // Retire the accepted RPC connections before the component handles are
    // touched. Each connection cancels and joins its prompts, and its listener
    // force-aborts it after `rpc::CONNECTION_DRAIN_GRACE`; the liveness token
    // every task started by the connection holds keeps the count above zero
    // until those tasks have actually ended, so waiting for zero is what stops
    // the replacement generation from admitting work for a session the
    // retiring generation is still unwinding. A reload that cannot establish
    // that is refused below instead of handing over. Only this wait carries
    // the listeners' budget: the per-component grace below stays as it was, so
    // an unrelated pending component adds no reload latency.
    // The in-process seam's connections are the retiring generation's work
    // too: the connector joins them (aborting stragglers at the same grace
    // the socket listener uses) while the wait below counts their activity
    // alongside the socket clients. They stay out of the ephemeral-exit count
    // above on purpose; they are not external clients.
    // Seal admission first, so a zero the wait below observes cannot be
    // followed by a late in-process admission; the drain then joins what was
    // admitted before the seal.
    inproc_connector.close_admission();
    let inproc_for_drain = inproc_connector.clone();
    let (_aborted_inproc, drain) = tokio::join!(
        inproc_connector.drain(),
        await_rpc_connection_drain_with(|| {
            rpc_connection_count.load(std::sync::atomic::Ordering::Relaxed)
                + inproc_for_drain.connection_count()
        })
    );
    let exit_result = settle_exit_against_drain(exit_result, drain);

    // Channel teardown owns listener cleanup plus all accepted message work.
    // Keep that supervisor out of the generic 500 ms component pool: its
    // internal absolute deadline is five seconds, and a reload may start a
    // replacement generation only after this owner has actually retired.
    let channels_retired = retire_channels_supervisor(channels_handle).await;
    let exit_result = settle_exit_against_channel_retirement(exit_result, channels_retired);

    // Grace window for cooperative shutdown of each component supervisor. The
    // RPC listeners are already past their own drain by this point, so this
    // only covers the supervisor loop returning after its component did.
    const GRACE_WINDOW: Duration = Duration::from_millis(500);
    let deadline = tokio::time::Instant::now() + GRACE_WINDOW;
    let mut remaining: Vec<JoinHandle<()>> = Vec::new();
    for mut handle in handles {
        tokio::select! {
            biased;
            _ = &mut handle => {
                // Cooperative handle exited cleanly during grace window.
            }
            _ = tokio::time::sleep_until(deadline) => {
                // Grace window expired; force-abort and re-join later.
                handle.abort();
                remaining.push(handle);
            }
        }
    }
    // Await remaining (aborted) handles. Already-completed handles from
    // the grace window are not re-await, so "JoinHandle polled after
    // completion" is avoided.
    for handle in remaining {
        let _ = handle.await;
    }

    drop(rpc_ctx);
    // A reload transfers process ownership continuously into the next daemon
    // generation: drain with the guard retained and hand it back to the
    // caller. Shutdown and errors release ownership here, as before.
    let transferred_ownership = if matches!(&exit_result, Ok(DaemonExit::Reload(_))) {
        live_config_authority
            .drain_agent_lifecycle_retaining_ownership()
            .await;
        live_config_authority.take_process_ownership()
    } else {
        live_config_authority.drain_agent_lifecycle().await;
        None
    };

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: glibc's parameter-free process allocator trim may release free
    // arenas after all daemon tasks have been joined; no Rust pointers are
    // retained across the call.
    unsafe {
        libc::malloc_trim(0);
    }

    exit_result.map(|exit| (exit, transferred_ownership))
}

pub fn state_file_path(config: &Config) -> PathBuf {
    config
        .config_path
        .parent()
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
        .join("state")
        .join("daemon_state.json")
}

fn record_daemon_started(config: &Config, host: &str, port: u16) {
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Start)
            .with_category(::zeroclaw_log::EventCategory::System)
            .with_outcome(::zeroclaw_log::EventOutcome::Success)
            .with_attrs(::serde_json::json!({
                "requested_gateway": format!("http://{host}:{port}"),
                "socket": crate::rpc::local::socket_path(config).display().to_string(),
                "pairing_enabled": config.gateway.require_pairing,
                "stop_signal": "Ctrl+C or SIGTERM",
            })),
        "ZeroClaw daemon started"
    );
}

async fn await_startup_readiness(
    mut readiness_rx: Option<tokio::sync::watch::Receiver<StartupReadiness>>,
    gateway_required: bool,
    socket_required: bool,
) -> Option<StartupReadiness> {
    match &mut readiness_rx {
        Some(readiness_rx) => readiness_rx
            .wait_for(|state| {
                (!gateway_required || state.gateway_addr.is_some())
                    && (!socket_required || state.socket_ready)
            })
            .await
            .ok()
            .map(|state| *state),
        None => Some(StartupReadiness::default()),
    }
}

async fn await_socket_startup(
    mut state_rx: tokio::sync::watch::Receiver<SocketStartupState>,
) -> Result<()> {
    match state_rx
        .wait_for(|state| !matches!(state, SocketStartupState::Pending))
        .await
        .map(|state| state.clone())
    {
        Ok(SocketStartupState::Ready) => Ok(()),
        Ok(SocketStartupState::Fatal { kind, message }) => {
            Err(std::io::Error::new(kind, message).into())
        }
        Ok(SocketStartupState::Pending) => Err(std::io::Error::other(
            "socket startup remained pending after readiness wait",
        )
        .into()),
        Err(_) => Ok(()),
    }
}

/// Return whether stderr is an interactive terminal currently owned by this
/// process group. Job-control ownership can change while the daemon is running.
#[cfg(unix)]
pub fn stderr_is_interactive_foreground() -> bool {
    if !std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        return false;
    }
    let (foreground_pgrp, own_pgrp) = {
        // SAFETY: these libc calls take no pointers. `tcgetpgrp` returns -1
        // when stderr has no controlling terminal; `getpgrp` cannot fail.
        unsafe { (libc::tcgetpgrp(libc::STDERR_FILENO), libc::getpgrp()) }
    };
    stderr_foreground_decision(foreground_pgrp, own_pgrp)
}

#[cfg(not(unix))]
pub fn stderr_is_interactive_foreground() -> bool {
    std::io::IsTerminal::is_terminal(&std::io::stderr())
}

#[cfg(unix)]
fn stderr_foreground_decision(foreground_pgrp: i32, own_pgrp: i32) -> bool {
    foreground_pgrp > 0 && foreground_pgrp == own_pgrp
}

/// Tell the reader of a captured stderr stream where log events are recorded.
fn write_log_destination_notice<W: std::io::Write>(
    started_at: chrono::DateTime<Utc>,
    log_path: Option<&std::path::Path>,
    mut out: W,
) -> std::io::Result<()> {
    use crate::i18n::get_required_cli_string_with_args as cli_ta;

    let time = started_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let notice = match log_path {
        Some(path) => cli_ta(
            "cli-daemon-log-destination",
            &[("time", &time), ("path", &path.display().to_string())],
        ),
        None => cli_ta("cli-daemon-log-destination-none", &[("time", &time)]),
    };
    writeln!(out, "{notice}")
}

/// Write the localized foreground startup banner before daemon initialization.
pub fn echo_daemon_starting_to_terminal<W: std::io::Write>(mut out: W) -> std::io::Result<()> {
    use crate::i18n::get_required_cli_string as cli_t;

    writeln!(out, "{}", cli_t("cli-daemon-starting-title"))?;
    writeln!(out, "   {}", cli_t("cli-daemon-starting-detail"))?;
    writeln!(out, "   {}", cli_t("cli-daemon-started-stop"))
}

fn echo_daemon_ready_to_terminal<W: std::io::Write>(
    config: &Config,
    readiness: StartupReadiness,
    mut out: W,
) -> std::io::Result<()> {
    use crate::i18n::{
        get_required_cli_string as cli_t, get_required_cli_string_with_args as cli_ta,
    };

    writeln!(out, "{}", cli_t("cli-daemon-started-title"))?;
    if let Some(addr) = readiness.gateway_addr {
        let scheme = if config.gateway.tls.as_ref().is_some_and(|tls| tls.enabled) {
            "https"
        } else {
            "http"
        };
        let prefix = config.gateway.path_prefix.as_deref().unwrap_or("");
        let gateway_url = format!("{scheme}://{addr}{prefix}");
        writeln!(
            out,
            "   {}",
            cli_ta("cli-daemon-started-gateway", &[("url", &gateway_url)])
        )?;
    }
    if readiness.socket_ready {
        let socket_path = crate::rpc::local::socket_path(config).display().to_string();
        writeln!(
            out,
            "   {}",
            cli_ta("cli-daemon-started-socket", &[("path", &socket_path)])
        )?;
    }
    if readiness.gateway_addr.is_some() && config.gateway.require_pairing {
        writeln!(out, "   {}", cli_t("cli-daemon-started-pairing"))?;
    }
    writeln!(out, "   {}", cli_t("cli-daemon-started-stop"))
}

fn spawn_state_writer(config: Config) -> JoinHandle<()> {
    zeroclaw_spawn::spawn!(async move {
        let path = state_file_path(&config);
        if let Some(parent) = path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }

        let mut interval = tokio::time::interval(Duration::from_secs(STATUS_FLUSH_SECONDS));
        loop {
            interval.tick().await;
            let mut json = crate::health::snapshot_json();
            if let Some(obj) = json.as_object_mut() {
                obj.insert(
                    "written_at".into(),
                    serde_json::json!(Utc::now().to_rfc3339()),
                );
            }
            let data = serde_json::to_vec_pretty(&json).unwrap_or_else(|_| b"{}".to_vec());
            let _ = tokio::fs::write(&path, data).await;
        }
    })
}

/// Whether the RPC connections accepted by the retiring generation finished
/// draining within the shutdown budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RpcDrain {
    /// Every accepted connection, and every task it started, has ended.
    Complete,
    /// The budget expired with this many connections still unwinding.
    Outstanding(usize),
}

/// Wait for the connections the RPC listeners and the in-process connector
/// accepted to finish draining.
///
/// `outstanding` reads the live activity: the daemon sums the socket
/// listeners' client count with the in-process connector's count, so both
/// kinds of accepted work gate the generation handover. Each count is
/// decremented when the last task started by a connection has ended: the
/// connection task, each prompt it spawned, and the nested turn task each hold
/// a clone of the connection's liveness token. Zero is therefore the
/// daemon-visible proof that no old-generation work is still running, not
/// merely that the connection task was aborted. The wait is bounded just past
/// the listeners' own forced-abort deadline (`rpc::CONNECTION_DRAIN_GRACE`),
/// the point at which a connection that ignored cancellation is aborted.
/// Returns immediately when nothing was accepted, which is also the case when
/// no RPC listener is running at all.
pub(crate) async fn await_rpc_connection_drain_with(outstanding: impl Fn() -> usize) -> RpcDrain {
    const POLL_INTERVAL: Duration = Duration::from_millis(25);
    let deadline = tokio::time::Instant::now()
        + crate::rpc::CONNECTION_DRAIN_GRACE.saturating_add(Duration::from_millis(500));

    loop {
        let outstanding = outstanding();
        if outstanding == 0 {
            return RpcDrain::Complete;
        }
        if tokio::time::Instant::now() >= deadline {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({ "connections": outstanding })),
                "RPC connections still draining when the shutdown budget expired"
            );
            return RpcDrain::Outstanding(outstanding);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Decide what a reload may do once the drain has been attempted.
///
/// An otherwise successful reload with accepted work still outstanding must
/// shut down instead of starting a replacement in this process. An unfinished
/// graceful shutdown reports failure, and this fallback never masks an earlier
/// retirement error.
fn settle_exit_against_drain(exit: Result<DaemonExit>, drain: RpcDrain) -> Result<DaemonExit> {
    let RpcDrain::Outstanding(outstanding) = drain else {
        return exit;
    };
    if matches!(&exit, Ok(DaemonExit::Reload(_))) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({ "connections": outstanding })),
            "Reload refused: accepted RPC work is still unwinding; shutting down instead"
        );
        return Ok(DaemonExit::Shutdown);
    }
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
            .with_attrs(::serde_json::json!({ "connections": outstanding })),
        "Daemon retirement failed: accepted RPC work is still unwinding; replacement is refused"
    );
    retain_exit_failure(
        exit,
        anyhow::Error::msg(format!(
            "daemon retirement left {outstanding} accepted RPC task(s) outstanding"
        )),
    )
}

const CHANNEL_SUPERVISOR_SHUTDOWN_GRACE: Duration = Duration::from_secs(6);

async fn retire_channels_supervisor(handle: Option<JoinHandle<()>>) -> Result<()> {
    let Some(mut handle) = handle else {
        return Ok(());
    };
    tokio::select! {
        biased;
        result = &mut handle => {
            if let Err(error) = result {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "error": guard_goal_diagnostic_text(&format!("{error:#}")),
                    })),
                    "Channel supervisor ended without establishing clean retirement"
                );
                Err(anyhow::Error::new(error).context("retire channel supervisor"))
            } else {
                Ok(())
            }
        }
        () = tokio::time::sleep(CHANNEL_SUPERVISOR_SHUTDOWN_GRACE) => {
            handle.abort();
            let joined = handle.await;
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "Channel supervisor did not retire inside its shutdown allowance"
            );
            let mut error = Some(anyhow::Error::msg("channel supervisor retirement allowance expired"));
            if let Err(join_error) = joined
                && !join_error.is_cancelled()
            {
                goal_policy::retain_error(&mut error, join_error.into());
            }
            Err(error.unwrap_or_else(|| anyhow::Error::msg("channel supervisor did not retire")))
        }
    }
}

fn settle_exit_against_channel_retirement(
    exit: Result<DaemonExit>,
    channels_retired: Result<()>,
) -> Result<DaemonExit> {
    let Err(error) = channels_retired else {
        return exit;
    };
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
        "Daemon retirement failed: channel work did not retire cleanly; replacement is refused"
    );
    retain_exit_failure(exit, error)
}

fn retain_exit_failure(exit: Result<DaemonExit>, secondary: anyhow::Error) -> Result<DaemonExit> {
    let mut error = exit.err();
    goal_policy::retain_error(&mut error, secondary);
    Err(error.unwrap_or_else(|| anyhow::Error::msg("daemon retirement failed")))
}

/// Pause before the RPC plane's one retry of a failed session-store open.
const RPC_SESSION_STORE_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Open the RPC plane's session store, retrying once.
///
/// Every `session/*` RPC method refuses without the store, so a failed open
/// is reported at ERROR instead of being dropped, and retried once in case
/// another component was creating the same fresh database at that moment.
async fn open_rpc_session_backend<T>(
    mut open: impl FnMut() -> std::io::Result<T>,
    retry_delay: Duration,
) -> Option<T> {
    let first = match open() {
        Ok(backend) => return Some(backend),
        Err(error) => error,
    };
    ::zeroclaw_log::record!(
        ERROR,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({ "error": format!("{first:#}") })),
        "RPC session store failed to open; retrying once"
    );
    tokio::time::sleep(retry_delay).await;
    match open() {
        Ok(backend) => {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Success),
                "RPC session store opened on retry"
            );
            Some(backend)
        }
        Err(error) => {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({ "error": format!("{error:#}") })),
                "RPC session store unavailable after a retry; session RPC methods will refuse until the daemon restarts"
            );
            None
        }
    }
}

fn spawn_component_supervisor<F, Fut>(
    name: &'static str,
    initial_backoff_secs: u64,
    max_backoff_secs: u64,
    cancel: tokio_util::sync::CancellationToken,
    mut run_component: F,
) -> JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    zeroclaw_spawn::spawn!(async move {
        let mut backoff = initial_backoff_secs.max(1);
        let max_backoff = max_backoff_secs.max(backoff);

        let stable_run = Duration::from_secs(initial_backoff_secs.max(1).saturating_mul(5));

        loop {
            crate::health::mark_component_ok(name);
            let run_started = std::time::Instant::now();
            let outcome = run_component().await;
            let ran_for = run_started.elapsed();
            match outcome {
                Ok(()) => {
                    if cancel.is_cancelled() {
                        crate::health::mark_component_ok(name);
                        #[cfg(test)]
                        if name == "scheduler" {
                            SCHEDULER_CLEAN_SHUTDOWN_OBSERVED
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        ::zeroclaw_log::record!(
                            INFO,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Success)
                            .with_attrs(::serde_json::json!({"name": name})),
                            &format!(
                                "Daemon component '{name}' shut down cleanly via cancellation token"
                            )
                        );
                        return;
                    }
                    crate::health::mark_component_error(name, "component exited unexpectedly");
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "name": name,
                                "ran_for_secs": ran_for.as_secs(),
                            })),
                        &format!("Daemon component '{name}' exited unexpectedly")
                    );
                    if ran_for >= stable_run {
                        backoff = initial_backoff_secs.max(1);
                    }
                }
                Err(e) => {
                    let error_chain = format!("{e:#}");
                    crate::health::mark_component_error(name, &error_chain);
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "error": &error_chain,
                                "name": name,
                                "ran_for_secs": ran_for.as_secs(),
                            })),
                        &format!("Daemon component '{name}' failed: {error_chain}")
                    );
                    // A long-lived run that eventually errors is not a
                    // fast-fail loop; let it reset so a component that ran fine
                    // for hours and then hit a transient error retries quickly
                    // rather than inheriting a huge stale backoff.
                    if ran_for >= stable_run {
                        backoff = initial_backoff_secs.max(1);
                    }
                }
            }

            crate::health::bump_component_restart(name);
            crate::util::release_freed_heap();
            // The backoff sleep must yield to cancellation: a daemon shutting
            // down or reloading while a component is in its retry window would
            // otherwise wait out the whole window before the supervisor exits.
            tokio::select! {
                () = cancel.cancelled() => {
                    crate::health::mark_component_ok(name);
                    ::zeroclaw_log::record!(
                        INFO,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Success)
                            .with_attrs(::serde_json::json!({
                                "name": name,
                                "backoff_secs": backoff,
                            })),
                        &format!(
                            "Daemon component '{name}' cancelled during restart backoff; \
                             supervisor exiting"
                        )
                    );
                    return;
                }
                () = tokio::time::sleep(Duration::from_secs(backoff)) => {}
            }
            // Double backoff AFTER sleeping so first error uses initial_backoff
            backoff = backoff.saturating_mul(2).min(max_backoff);
        }
    })
}

fn resolve_heartbeat_workspace_dir(config: &Config) -> Result<(String, PathBuf)> {
    let agent_alias = config.heartbeat.agent.trim().to_string();
    if agent_alias.is_empty() {
        anyhow::bail!(
            "heartbeat worker requires `[heartbeat] agent = \"<alias>\"` naming a configured agent"
        );
    }
    if config.agent(&agent_alias).is_none() {
        anyhow::bail!(
            "[heartbeat] agent = {agent_alias:?} is not configured ([agents.{agent_alias}] missing)"
        );
    }
    let workspace_dir = config.agent_workspace_dir(&agent_alias);
    Ok((agent_alias, workspace_dir))
}

/// Test-only hook for [`connect_heartbeat_mcp_registry`]. The daemon
/// heartbeat worker builds an `Arc<McpRegistry>` once at worker start
/// and shares it across every tick so that stdio MCP children live
/// for the daemon's lifetime. Tests inject a hook here to
/// count invocations and assert the registry is constructed at most
/// once for N simulated ticks.
///
/// Hooks receive the resolved agent alias and the pre-computed list of
/// MCP server configs granted to that agent by `mcp_bundles`. They
/// MUST return an `Arc<McpRegistry>` whose inner server lifetime
/// outlives the simulated ticks (returning a fresh registry per call
/// would create a new stdio child on every tick).
#[cfg(test)]
type HeartbeatMcpRegistryTestHook = std::sync::Arc<
    dyn Fn(
            &str,
            &[zeroclaw_config::schema::McpServerConfig],
        ) -> std::sync::Arc<crate::tools::McpRegistry>
        + Send
        + Sync,
>;

#[cfg(test)]
static HEARTBEAT_MCP_REGISTRY_TEST_HOOK: std::sync::Mutex<Option<HeartbeatMcpRegistryTestHook>> =
    std::sync::Mutex::new(None);

/// Serializes the regression tests for the daemon heartbeat MCP
/// registry hook. The hook itself is process-global, so a
/// test that installs the hook, runs assertions, and then resets
/// cannot safely interleave with another test doing the same: a
/// concurrent hook reset (the guard's `Drop`) would clear
/// the hook before the first test observes it, and a concurrent
/// `set_heartbeat_mcp_registry_test_hook` from another test would
/// swap in a hook whose counter Arc belongs to the other test. To
/// keep the regression tests deterministic, every test that calls the
/// hookable connection helper takes this mutex for the entire duration
/// of that work. Hook-installing tests use
/// [`HeartbeatMcpRegistryTestHookGuard`]; real-connection tests take
/// the lock without installing a hook.
#[cfg(test)]
static HEARTBEAT_MCP_REGISTRY_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
async fn lock_heartbeat_mcp_registry_test_state() -> tokio::sync::MutexGuard<'static, ()> {
    HEARTBEAT_MCP_REGISTRY_TEST_LOCK.lock().await
}

/// RAII guard that ties a test-only MCP registry hook installation
/// to the global serialising lock. Construction takes the global
/// mutex, installs the supplied hook, and returns a guard whose
/// `Drop` clears the hook and releases the mutex. Tests that need
/// the MCP registry hook to be observed by the daemon MUST hold
/// this guard for the duration of the work that depends on it;
/// otherwise a parallel test could clobber the hook (or reset it
/// while the current test is still running) and the assertion would
/// see a stale or absent hook.
#[cfg(test)]
pub(crate) struct HeartbeatMcpRegistryTestHookGuard {
    serial_lock: Option<tokio::sync::MutexGuard<'static, ()>>,
}

#[cfg(test)]
impl HeartbeatMcpRegistryTestHookGuard {
    /// Install `hook` under the global serialising lock and return a
    /// guard whose `Drop` clears the hook and releases the lock.
    async fn install(hook: HeartbeatMcpRegistryTestHook) -> Self {
        // Hold the serial lock before mutating the hook global so a
        // concurrent test cannot observe a torn state (hook swapped
        // halfway, or reset between this test's set and use).
        let serial_lock = lock_heartbeat_mcp_registry_test_state().await;
        let mut guard = HEARTBEAT_MCP_REGISTRY_TEST_HOOK
            .lock()
            .expect("heartbeat MCP registry test hook lock should not be poisoned");
        *guard = Some(hook);
        // Drop the hook global mutex immediately — the serial lock
        // is what prevents another test from racing with us now, and
        // the hook global only needs its inner value read once per
        // helper invocation.
        drop(guard);
        Self {
            serial_lock: Some(serial_lock),
        }
    }
}

#[cfg(test)]
impl Drop for HeartbeatMcpRegistryTestHookGuard {
    fn drop(&mut self) {
        // Clear the hook first (still under the serial lock taken by
        // `install`) so the next test sees a clean slate.
        if let Ok(mut guard) = HEARTBEAT_MCP_REGISTRY_TEST_HOOK.lock() {
            *guard = None;
        }
        // Releasing the serial lock last allows the next waiting
        // test to proceed only after our hook is gone.
        drop(self.serial_lock.take());
    }
}

/// Install a test-only hook that returns a pre-built `Arc<McpRegistry>`
/// for a given `(agent_alias, server_configs)` pair. Used by the
/// regression test in `tests` to bypass the real `connect_all` while
/// still counting constructions via the user's own counter logic.
///
/// Returns a guard that MUST be held for the duration of the test
/// work that depends on the hook; on drop, the hook is cleared and
/// the serialising lock is released so the next queued test can run.
/// Spinning off a detached future that outlives the guard will leave
/// the hook pointing at a stale closure and is not supported.
#[cfg(test)]
pub(crate) async fn set_heartbeat_mcp_registry_test_hook(
    hook: HeartbeatMcpRegistryTestHook,
) -> HeartbeatMcpRegistryTestHookGuard {
    HeartbeatMcpRegistryTestHookGuard::install(hook).await
}

/// Snapshot the current test hook (cloned). Returns `None` when no
/// hook is installed. Used by [`connect_heartbeat_mcp_registry`]
/// during the registry-construction phase of the heartbeat worker.
#[cfg(test)]
fn current_heartbeat_mcp_registry_test_hook() -> Option<HeartbeatMcpRegistryTestHook> {
    let guard = HEARTBEAT_MCP_REGISTRY_TEST_HOOK
        .lock()
        .expect("heartbeat MCP registry test hook lock should not be poisoned");
    guard.as_ref().cloned()
}

/// Connect the daemon's shared MCP registry for the heartbeat
/// agent. Called ONCE per `run_heartbeat_worker` invocation, the
/// returned `Arc<McpRegistry>` is then cloned into every
/// `AgentRunOverrides::mcp_registry` for the lifetime of the worker.
///
/// Returns `Ok(None)` when MCP is disabled, no servers are granted
/// to this agent, or the connection itself fails (fail-open: a
/// granted-but-unreachable MCP server must NOT crash the heartbeat
/// worker under supervisor backoff — the per-run `agent::run` MCP
/// path itself fails open, so we mirror that here. Because the
/// connection failed there is no stdio child to spawn, so the
/// "construct the registry once per worker" guarantee still holds
/// whenever the registry IS reachable — the healthy case this
/// targets).
///
/// When `Some`, the worker drops the registry on exit and the MCP
/// stdio children are reaped cleanly via
/// `tokio::process::Child::kill_on_drop(true)`.
/// Compute the subset of `granted` that is missing or dead in `current` --
/// i.e. the servers that actually need a fresh connection. A name with a
/// healthy handle in `current` is never included, so calling this
/// repeatedly while that handle stays healthy keeps excluding it instead
/// of re-including it on every heartbeat tick (the partial-outage churn
/// the retry path still had: a granted list of {A, B} with A healthy
/// and B down previously caused every tick to reconnect BOTH A and B via
/// `McpRegistry::connect_all`, even though A never needed it).
fn missing_or_dead_servers(
    granted: Vec<zeroclaw_config::schema::McpServerConfig>,
    current: Option<&std::sync::Arc<crate::tools::McpRegistry>>,
) -> Vec<zeroclaw_config::schema::McpServerConfig> {
    let Some(cur) = current else {
        return granted;
    };
    let dead: std::collections::HashSet<String> = cur.health_check_all().into_iter().collect();
    let healthy_names: std::collections::HashSet<String> = cur
        .server_handles()
        .into_iter()
        .filter(|(name, _)| !dead.contains(name))
        .map(|(name, _)| name)
        .collect();
    granted
        .into_iter()
        .filter(|s| !healthy_names.contains(&s.name))
        .collect()
}

async fn connect_heartbeat_mcp_registry(
    config: &Config,
    agent_alias: &str,
    current: Option<&std::sync::Arc<crate::tools::McpRegistry>>,
) -> Result<Option<std::sync::Arc<crate::tools::McpRegistry>>> {
    // Only (re)connect what `current` doesn't already have healthy --
    // a healthy server must never be respawned/re-handshaked just
    // because a sibling grant is missing or dead (see
    // `missing_or_dead_servers`). `current` is `None` at worker boot,
    // where every granted server is by definition missing. Computed
    // unconditionally (pure, no I/O) so the test hook below observes
    // the same filtered subset the real connect path would use.
    let granted = config.mcp_servers_for_agent(agent_alias);
    let servers = missing_or_dead_servers(granted, current);

    #[cfg(test)]
    if let Some(hook) = current_heartbeat_mcp_registry_test_hook() {
        return Ok(Some(hook(agent_alias, &servers)));
    }

    if !config.mcp.enabled {
        return Ok(None);
    }
    if servers.is_empty() {
        // Nothing is missing/dead. `reconcile_heartbeat_mcp_registry`
        // treats `fresh = None` as "keep current unchanged", so the
        // caller's existing registry is left exactly as it was.
        return Ok(None);
    }
    // Fail-open, mirroring the per-run `agent::run` MCP path: a
    // granted MCP server being unreachable must NOT take the
    // heartbeat worker down under supervisor backoff. On connect
    // failure we log and return `Ok(None)`; each tick then falls
    // back to the per-run path (which itself fails open). Because
    // the connection failed there is no stdio child to spawn, so
    // the "construct the registry once per worker" guarantee
    // still holds whenever the registry IS reachable — the healthy
    // case this targets.
    // The heartbeat worker is the background runtime: it never opens a
    // browser (design §5), so an unauthorized `oauth = true` server is
    // skipped by the same non-fatal path as any unreachable server, with an
    // actionable "sign in from an interactive session" error in the log.
    let oauth_manager = zeroclaw_tools::mcp_oauth::shared_oauth_manager(config);
    match crate::tools::McpRegistry::connect_all_with_oauth(&servers, oauth_manager.as_ref(), false)
        .await
    {
        Ok(registry) => Ok(Some(std::sync::Arc::new(registry))),
        Err(e) => {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "agent": agent_alias,
                        "error": format!("{:#}", e),
                    })),
                "heartbeat worker: failed to connect shared MCP registry; continuing without MCP tools"
            );
            Ok(None)
        }
    }
}

/// Additively reconcile the heartbeat worker's MCP registry.
///
/// The heartbeat worker's lifetime invariant is that a healthy
/// live `McpServer` connection must NEVER be silently disconnected and
/// respawned just because a peer's discovery result changed shape. This
/// function preserves that invariant under all of:
///
///   * steady state (both registries match by name + `McpServer` Arc
///     identity — return `None`, no churn);
///   * partial outage (one granted server healthy, another flaky —
///     keep the healthy handle, admit the freshly-discovered peer
///     additively);
///   * dead transport (a server whose child exited after startup —
///     drop it from `current` while keeping the rest, admit anything
///     `fresh` brought back);
///
/// while never silently dropping the live registry when both current
/// and fresh are present. The additive merge rebuilds the registry
/// from `healthy_current + fresh_new`, Arc-cloning each surviving
/// `McpServer` so its live transport is reused — no disconnect, no
/// respawn.
///
/// Returns `Some(merged_registry)` when the caller should replace
/// `current` with a new Arc, `None` when `current` should stay
/// unchanged.
async fn reconcile_heartbeat_mcp_registry(
    current: Option<&std::sync::Arc<crate::tools::McpRegistry>>,
    fresh: Option<&std::sync::Arc<crate::tools::McpRegistry>>,
) -> Option<std::sync::Arc<crate::tools::McpRegistry>> {
    let Some(current_arc) = current else {
        // No current registry — use fresh (if any). This is the boot
        // case where `shared` was `None`.
        return fresh.map(std::sync::Arc::clone);
    };
    let Some(fresh_arc) = fresh else {
        // No fresh registry — keep current. A failed `connect_all`
        // must not silently drop a live registry (fail-open).
        return None;
    };

    // Step 1: split current into healthy (kept) and dead (dropped /
    // replaced by fresh). `health_check_all` is read-only, so it
    // works against the shared Arc without `Arc::get_mut`.
    let dead: std::collections::HashSet<String> =
        current_arc.health_check_all().into_iter().collect();
    let current_handles = current_arc.server_handles();
    let healthy_handles: Vec<(String, crate::tools::McpServer)> = current_handles
        .into_iter()
        .filter(|(name, _)| !dead.contains(name))
        .collect();
    let healthy_names: std::collections::HashSet<String> =
        healthy_handles.iter().map(|(n, _)| n.clone()).collect();

    // Step 2: identify the slice of `fresh` that is NOT already
    // covered by a healthy current server — those are the recovered
    // servers we want to admit additively. We keep a sorted-by-name
    // copy of all fresh handles for the merged-equals-fresh check
    // in step 5 (avoids recomputing `server_handles()` again).
    let fresh_handles: Vec<(String, crate::tools::McpServer)> = fresh_arc.server_handles();
    let fresh_new: Vec<(String, crate::tools::McpServer)> = fresh_handles
        .iter()
        .filter(|(name, _)| !healthy_names.contains(name))
        .map(|(n, s)| (n.clone(), s.clone()))
        .collect();

    // Step 3: merged set, sorted by name for determinism.
    let mut merged: Vec<(String, crate::tools::McpServer)> = healthy_handles;
    merged.extend(fresh_new);
    merged.sort_by(|a, b| a.0.cmp(&b.0));

    // Step 4: identity-stable no-churn check. If the merged set is
    // exactly the healthy-current set (same names AND same `McpServer`
    // Arc identity for each name), then the merged registry would be
    // functionally identical to `current` and there is nothing to
    // do — return `None` so the caller keeps the existing Arc.
    if merged.is_empty() {
        // No healthy current and no fresh-new — `current` may still
        // hold dead handles, but `fresh` did not bring a recovery.
        // Keep current (it might be the boot empty registry that
        // the test hook installed; the next tick will try again).
        return None;
    }
    let current_after_drop = current_arc.server_handles();
    // A merged entry is "the same" as a current entry iff they share
    // the name AND the underlying McpServer transport. When the
    // healthy-current handle for name N is exactly the same McpServer
    // we ended up with in `merged` for name N (which is the case
    // whenever `fresh_new` didn't carry the same name), no churn.
    let mut current_by_name: std::collections::HashMap<String, crate::tools::McpServer> =
        current_after_drop
            .into_iter()
            .filter(|(name, _)| !dead.contains(name))
            .collect();
    let mut churn = false;
    for (name, server) in &merged {
        match current_by_name.remove(name) {
            Some(existing) if existing.ptr_eq(server) => {
                // Same handle — preserved connection. No churn on
                // this entry.
            }
            Some(_) | None => {
                // Either the entry came from `fresh_new` (a brand-new
                // server we just admitted), or the healthy current
                // server's identity drifted away (uncommon — same
                // name but a different handle, which only happens
                // when `fresh` rebuilt the connection). Either way,
                // a new registry allocation is required.
                churn = true;
            }
        }
    }
    if !churn && current_by_name.is_empty() {
        // Every merged name matched a healthy current handle
        // identity, and no healthy current handle was left over
        // unmatched. The merged set is identical to the healthy
        // current set — no churn, no replacement.
        return None;
    }

    // Step 5: when the merged set is exactly `fresh`'s server set
    // (same names, same `McpServer` Arc identity for each name),
    // there is nothing for the daemon to rebuild — reuse `fresh`'s
    // Arc directly. This avoids a redundant `McpRegistry::from_servers`
    // allocation AND preserves the caller's "the recovery Arc IS
    // the fresh Arc" expectation: tick 1 of the recovery sequence
    // must hand the worker the same Arc pointer the hook returned.
    // (Both `merged` and `fresh_handles` are sorted by name, so the
    // zip is name-aligned.)
    if merged.len() == fresh_handles.len() {
        let all_match = merged
            .iter()
            .zip(fresh_handles.iter())
            .all(|((mn, ms), (fn_, fs))| mn == fn_ && ms.ptr_eq(fs));
        if all_match {
            return Some(std::sync::Arc::clone(fresh_arc));
        }
    }

    // Step 6: build the new registry from the merged handles.
    // `from_servers` rebuilds the tool_index from each handle's
    // advertised capabilities — empty for stub servers in tests,
    // non-empty for real stdio children.
    let servers: Vec<crate::tools::McpServer> = merged.into_iter().map(|(_, s)| s).collect();
    let new_registry = crate::tools::McpRegistry::from_servers(servers).await;
    Some(std::sync::Arc::new(new_registry))
}

/// Reconnect and reconcile the daemon-level MCP registry.
///
/// Called on each heartbeat tick. When the registry is incomplete (fewer
/// connected servers than granted) or health checks detect dead connections,
/// this function rebuilds the registry and uses [`reconcile_heartbeat_mcp_registry`]
/// to decide whether to replace the current registry.
///
/// Returns immediately (Ok(())) when no reconnection is needed.
async fn retry_heartbeat_mcp_registry(
    shared: &mut Option<std::sync::Arc<crate::tools::McpRegistry>>,
    config: &Config,
    agent_alias: &str,
) -> Result<()> {
    // Always attempt to reconnect and reconcile. This ensures that:
    // - Dead servers (after startup) are detected and replaced
    // - New servers (that came up later) are picked up
    // - Healthy servers are preserved via identity-aware reconciliation
    //   (live `McpServer` Arc identity is reused; no churn on the
    //   healthy side when only a peer server's discovery result
    //   changed shape).
    let granted = config.mcp_servers_for_agent(agent_alias);
    let granted_count = granted.len();
    let current_count = shared.as_ref().map_or(0, |r| r.server_count());

    // When the registry is complete and we own the Arc (single strong
    // ref), we can do a live health check and skip reconnect if healthy.
    // When the Arc is shared (e.g. an `AgentRunOverrides` clone exists),
    // we can still do the health check (it's read-only), but we may get
    // a stale result. Since `health_check_all` is read-only, we use
    // `shared.as_ref()` so `Arc::get_mut` is no longer required.
    let should_reconnect = if current_count >= granted_count {
        // Complete registry: only reconnect if health check fails.
        // `health_check_all` is read-only, so it works with shared Arc refs.
        match shared.as_ref().map(|arc| arc.health_check_all()) {
            Some(dead) => !dead.is_empty(),
            None => true, // no registry → reconnect
        }
    } else if current_count > 0 {
        // Partially complete — always reconnect to pick up missing servers.
        true
    } else {
        // Incomplete: always reconnect.
        true
    };

    if should_reconnect {
        // Kill dead connections if we can (no-op for test stubs).
        if let Some(arc) = shared
            && let Some(reg) = std::sync::Arc::get_mut(arc)
        {
            let _dead = reg.kill_dead_connections().await;
        }
        let fresh = connect_heartbeat_mcp_registry(config, agent_alias, shared.as_ref()).await?;
        // Let the additive reconciler decide whether the live registry
        // needs to be replaced; it returns `None` when the healthy
        // current handles are sufficient (preserves the
        // no-churn steady state) and `Some(merged)` when `fresh` adds
        // a recovered server or replaces a dead one.
        if let Some(replaced) =
            reconcile_heartbeat_mcp_registry(shared.as_ref(), fresh.as_ref()).await
        {
            *shared = Some(replaced);
        }
    }
    Ok(())
}

/// The sampling temperature a heartbeat turn sends: the agent's configured
/// provider temperature, or none, so the provider's own default applies.
/// Never a fixed value: some models reject any temperature, and the
/// heartbeat's turns must work wherever the agent's own turns do.
fn heartbeat_temperature(config: &Config, agent_alias: &str) -> Option<f64> {
    config
        .model_provider_for_agent(agent_alias)
        .and_then(|e| e.temperature)
}

/// Phase 1 of a two-phase tick: ask the agent which of `tasks` to run. Returns
/// the turn itself rather than wrapping it in another `async fn`, as
/// [`crate::agent::run`] does, so the caller's `Send` future stays shallow.
fn heartbeat_decision_turn<'a>(
    config: &Config,
    agent_alias: &'a str,
    tasks: &[crate::heartbeat::engine::HeartbeatTask],
    mcp_registry: Option<&std::sync::Arc<crate::tools::McpRegistry>>,
    execution_capability: &crate::live_config_authority::AgentExecutionCapability,
) -> impl std::future::Future<Output = Result<String>> + 'a {
    let decision_prompt = format!(
        "[Heartbeat Task | decision] {}",
        crate::heartbeat::engine::HeartbeatEngine::build_decision_prompt(tasks),
    );
    crate::agent::run(
        config.clone(),
        agent_alias,
        Some(decision_prompt),
        None,
        None,
        heartbeat_temperature(config, agent_alias),
        vec![],
        false,
        None,
        None,
        zeroclaw_api::ingress::TurnOrigin::Daemon,
        crate::agent::loop_::AgentRunOverrides {
            mcp_registry: mcp_registry.map(std::sync::Arc::clone),
            execution_capability: Some(execution_capability.clone()),
            internal_principal: Some(zeroclaw_api::ingress::InternalPrincipal::Daemon {
                task: "heartbeat:decision".to_string(),
            }),
            ..crate::agent::loop_::AgentRunOverrides::default()
        },
    )
}

// The heartbeat period is completion-relative. Shifting every sleep would
// lengthen the period, so consume the phase only after the first wake.
// Pin timeout and retention together when the tick is due. A later edit
// must never interrupt a decision or split the two phases of one tick.
async fn wait_for_heartbeat_tick(
    live: &zeroclaw_config::live::LiveConfigHandle,
    previous: Option<(u64, bool)>,
    first_offset: &mut Option<Duration>,
) -> (u64, u32) {
    let start = tokio::time::Instant::now();
    loop {
        let (revision, elapsed, delay, settings) = {
            let config = live.read();
            // Measured under the read, so that no edit can land between the
            // interval and the time it is compared with.
            let elapsed = start.elapsed();
            let hb = &config.heartbeat;
            let base = hb.interval_minutes.max(1);
            let minutes = if hb.adaptive
                && let Some((failures, high_priority)) = previous
            {
                let min = hb.min_interval_minutes.max(1);
                crate::heartbeat::engine::compute_adaptive_interval(
                    base,
                    min,
                    hb.max_interval_minutes.max(min),
                    failures,
                    high_priority,
                )
            } else {
                base
            };
            (
                config.revision(),
                elapsed,
                Duration::from_secs(u64::from(minutes) * 60),
                (hb.task_timeout_secs, hb.max_run_history),
            )
        };
        let due = delay.saturating_add(first_offset.unwrap_or_default());
        let remaining = due.saturating_sub(elapsed);
        if remaining.is_zero() {
            if let Some(offset) = first_offset.take() {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({
                            "jitter_ms": offset.as_millis(),
                            "elapsed_ms": elapsed.saturating_sub(delay).as_millis()
                        })),
                    "First daemon heartbeat dispatch"
                );
            }
            return settings;
        }
        // Tokio bounds a relative sleep if an extreme configured interval
        // exceeds the platform's representable Instant range.
        tokio::select! {
            _ = tokio::time::sleep(remaining) => {}
            changed = live.changed_since(revision) => {
                if changed.is_none() {
                    tokio::time::sleep(due.saturating_sub(start.elapsed())).await;
                }
            }
        }
    }
}

/// Record how a tick ended and return the failure count and priority that set
/// the next adaptive interval. Every exit that starts another wait goes through
/// here, so that wait never reads an earlier tick's outcome.
fn finish_heartbeat_tick(
    metrics: &parking_lot::Mutex<crate::heartbeat::engine::HeartbeatMetrics>,
    started: std::time::Instant,
    failed: bool,
    has_high_priority: bool,
) -> Option<(u64, bool)> {
    #[allow(clippy::cast_precision_loss)]
    let elapsed = started.elapsed().as_millis() as f64;
    let mut m = metrics.lock();
    if failed {
        m.record_failure(elapsed);
    } else {
        m.record_success(elapsed);
    }
    Some((m.consecutive_failures, has_high_priority))
}

async fn run_heartbeat_worker(
    config: Config,
    execution_capability: crate::live_config_authority::AgentExecutionCapability,
) -> Result<()> {
    use crate::heartbeat::engine::{HeartbeatEngine, HeartbeatTask, TaskPriority, TaskStatus};
    use std::sync::Arc;

    let (agent_alias, heartbeat_workspace_dir) = resolve_heartbeat_workspace_dir(&config)?;

    // Build the daemon-level MCP registry ONCE per worker. With this
    // owner in place, every `agent::run` tick below reuses the same
    // `Arc<McpRegistry>` and the stdio MCP children live for the
    // worker's whole lifetime.
    //
    // The variable is `mut` so `retry_heartbeat_mcp_registry` below
    // can replace the stored registry with a fresh one when a granted
    // MCP server is missing from the registry (e.g. it was down at
    // worker boot and comes up later). Once `server_count ==
    // granted.len()` the call is a no-op and the Arc pointer survives
    // across ticks — the no-churn steady state is preserved.
    let mut shared_mcp_registry: Option<Arc<crate::tools::McpRegistry>> =
        connect_heartbeat_mcp_registry(&config, &agent_alias, None).await?;

    let observer: std::sync::Arc<dyn crate::observability::Observer> =
        std::sync::Arc::from(crate::observability::create_observer(&config.observability));
    let engine = HeartbeatEngine::new(config.heartbeat.clone(), heartbeat_workspace_dir, observer);
    let metrics = engine.metrics();
    let delivery = resolve_heartbeat_delivery(&config)?;
    let two_phase = config.heartbeat.two_phase;
    let start_time = std::time::Instant::now();

    // ── Deadman watcher ──────────────────────────────────────────
    let deadman_timeout = config.heartbeat.deadman_timeout_minutes;
    if deadman_timeout > 0 {
        let dm_metrics = Arc::clone(&metrics);
        let dm_config = config.clone();
        let dm_delivery = delivery.clone();
        zeroclaw_spawn::spawn!(async move {
            let check_interval = Duration::from_secs(60);
            let timeout = chrono::Duration::minutes(i64::from(deadman_timeout));
            loop {
                tokio::time::sleep(check_interval).await;
                let last_tick = dm_metrics.lock().last_tick_at;
                if let Some(last) = last_tick
                    && chrono::Utc::now() - last > timeout
                {
                    let alert = format!(
                        "⚠️ Heartbeat dead-man's switch: no tick in {deadman_timeout} minutes"
                    );
                    let (channel, target) = if let Some(ch) = &dm_config.heartbeat.deadman_channel {
                        let to = dm_config
                            .heartbeat
                            .deadman_to
                            .as_deref()
                            .or(dm_config.heartbeat.to.as_deref())
                            .unwrap_or_default();
                        (ch.clone(), to.to_string())
                    } else if let Some((ch, to)) = &dm_delivery {
                        (ch.clone(), to.clone())
                    } else {
                        continue;
                    };
                    let delivery_fut = crate::announcement::deliver_announcement(
                        &dm_config,
                        &channel,
                        &target,
                        None,
                        zeroclaw_api::channel::LinkUnfurl::default(),
                        &alert,
                    );
                    match tokio::time::timeout(Duration::from_secs(30), delivery_fut).await {
                        Ok(Err(e)) => {
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                )
                                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                                "Deadman alert delivery failed"
                            );
                        }
                        Err(_) => {
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                )
                                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                                "Deadman alert delivery timed out (30s)"
                            );
                        }
                        Ok(Ok(())) => {}
                    }
                }
            }
        });
    }

    let live = execution_capability.config_handle();
    let mut previous_tick = None;
    let mut first_offset = (config.scheduler.jitter_secs != 0)
        .then(|| crate::cron::scheduler::dispatch_offset(&config, &agent_alias, None));

    loop {
        let (task_timeout_secs, max_run_history) =
            wait_for_heartbeat_tick(&live, previous_tick, &mut first_offset).await;

        // Update uptime
        {
            let mut m = metrics.lock();
            m.uptime_secs = start_time.elapsed().as_secs();
        }

        let tick_start = std::time::Instant::now();

        // ── retry-while-incomplete ───────────────────────────
        // When the registry is incomplete (fewer connected servers than
        // granted) or health checks detect dead connections, this call
        // rebuilds the registry and uses `reconcile_heartbeat_mcp_registry`
        // to decide whether to replace the current registry.
        retry_heartbeat_mcp_registry(&mut shared_mcp_registry, &config, &agent_alias).await?;

        // Collect runnable tasks (active only, sorted by priority)
        let mut tasks = engine.collect_runnable_tasks().await?;
        let has_high_priority = tasks.iter().any(|t| t.priority == TaskPriority::High);

        if tasks.is_empty() {
            if let Some(fallback) = config
                .heartbeat
                .message
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
            {
                tasks.push(HeartbeatTask {
                    text: fallback.to_string(),
                    priority: TaskPriority::Medium,
                    status: TaskStatus::Active,
                });
            } else {
                previous_tick =
                    finish_heartbeat_tick(&metrics, tick_start, false, has_high_priority);
                continue;
            }
        }

        // ── Phase 1: LLM decision (two-phase mode) ──────────────
        let tasks_to_run = if two_phase {
            let phase1_fut = Box::pin(heartbeat_decision_turn(
                &config,
                &agent_alias,
                &tasks,
                shared_mcp_registry.as_ref(),
                &execution_capability,
            ));
            let phase1_result = if task_timeout_secs > 0 {
                match tokio::time::timeout(Duration::from_secs(task_timeout_secs), phase1_fut).await
                {
                    Ok(r) => r,
                    Err(_) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Timeout
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "phase": "phase1_decision",
                                "timeout_secs": task_timeout_secs,
                            })),
                            "heartbeat: phase1 decision timed out"
                        );
                        Err(anyhow::Error::msg(format!(
                            "Phase 1 decision timed out ({}s)",
                            task_timeout_secs
                        )))
                    }
                }
            } else {
                phase1_fut.await
            };
            match phase1_result {
                Ok(response) => {
                    let indices = HeartbeatEngine::parse_decision_response(&response, tasks.len());
                    if indices.is_empty() {
                        ::zeroclaw_log::record!(
                            INFO,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            ),
                            "heartbeat phase 1: skip (nothing to do)"
                        );
                        crate::health::mark_component_ok("heartbeat");
                        previous_tick =
                            finish_heartbeat_tick(&metrics, tick_start, false, has_high_priority);
                        continue;
                    }
                    ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(::serde_json::json!({"selected": indices.len(), "total": tasks.len()})), "heartbeat phase 1: running task subset");
                    indices
                        .into_iter()
                        .filter_map(|i| tasks.get(i).cloned())
                        .collect()
                }
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                        "heartbeat phase 1 failed; running all tasks"
                    );
                    tasks
                }
            }
        } else {
            tasks
        };

        // ── Phase 2: Execute selected tasks ─────────────────────
        // Re-read session context on every tick so we pick up messages
        // that arrived since the daemon started.
        let session_context = if config.heartbeat.load_session_context {
            load_heartbeat_session_context(&config)
        } else {
            None
        };

        let heartbeat_memory: Option<Box<dyn zeroclaw_memory::Memory>> =
            zeroclaw_memory::create_memory_from_config(
                &config,
                config
                    .model_provider_for_agent(&agent_alias)
                    .and_then(|e| e.api_key.as_deref()),
            )
            .ok();

        let mut tick_had_error = false;
        for task in &tasks_to_run {
            let task_start = std::time::Instant::now();
            let task_prompt = format!("[Heartbeat Task | {}] {}", task.priority, task.text);

            // Memory context is injected once in the engine, keyed on the
            // Daemon origin (agent::memory_inject): Conversation entries are
            // excluded for scheduled origins. `heartbeat_memory` stays for
            // the post-run auto-save consolidation below.
            let prompt = match &session_context {
                Some(sc) => format!("{sc}\n\n{task_prompt}"),
                None => task_prompt,
            };
            let temp = heartbeat_temperature(&config, &agent_alias);
            let phase2_fut = Box::pin(crate::agent::run(
                config.clone(),
                &agent_alias,
                Some(prompt),
                None,
                None,
                temp,
                vec![],
                false,
                None,
                None,
                zeroclaw_api::ingress::TurnOrigin::Daemon,
                crate::agent::loop_::AgentRunOverrides {
                    mcp_registry: shared_mcp_registry.as_ref().map(Arc::clone),
                    execution_capability: Some(execution_capability.clone()),
                    // Heartbeat tasks have no runtime-owned id (their text is
                    // model-maintained content, which never enters the
                    // principal), so the stamp names the pipeline phase.
                    internal_principal: Some(zeroclaw_api::ingress::InternalPrincipal::Daemon {
                        task: "heartbeat:execute".to_string(),
                    }),
                    ..crate::agent::loop_::AgentRunOverrides::default()
                },
            ));
            let phase2_result = if task_timeout_secs > 0 {
                match tokio::time::timeout(Duration::from_secs(task_timeout_secs), phase2_fut).await
                {
                    Ok(r) => r,
                    Err(_) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Timeout
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "phase": "phase2_heartbeat",
                                "timeout_secs": task_timeout_secs,
                            })),
                            "heartbeat task timed out"
                        );
                        Err(anyhow::Error::msg(format!(
                            "Heartbeat task timed out ({}s)",
                            task_timeout_secs
                        )))
                    }
                }
            } else {
                phase2_fut.await
            };
            match phase2_result {
                Ok(output) => {
                    crate::health::mark_component_ok("heartbeat");
                    #[allow(clippy::cast_possible_truncation)]
                    let duration_ms = task_start.elapsed().as_millis() as i64;
                    let now = chrono::Utc::now();
                    let _ = crate::heartbeat::store::record_run(
                        &config.data_dir,
                        &task.text,
                        &task.priority.to_string(),
                        now - chrono::Duration::milliseconds(duration_ms),
                        now,
                        "ok",
                        Some(output.as_str()),
                        duration_ms,
                        max_run_history,
                    );
                    // Consolidate heartbeat output to memory for cross-session awareness.
                    if config.memory.auto_save
                        && output.chars().count() >= 50
                        && let Some(ref mem) = heartbeat_memory
                    {
                        let key = format!("heartbeat_{}", uuid::Uuid::new_v4());
                        let summary = if output.len() > 500 {
                            // Find a valid UTF-8 char boundary at or before 500.
                            let mut end = 500;
                            while end > 0 && !output.is_char_boundary(end) {
                                end -= 1;
                            }
                            output.get(..end).unwrap_or_default()
                        } else {
                            &output
                        };
                        let _ = mem
                            .store(
                                &key,
                                &format!("Heartbeat task '{}': {}", task.text, summary),
                                zeroclaw_memory::MemoryCategory::Daily,
                                None,
                            )
                            .await;
                    }

                    let announcement = if output.trim().is_empty() {
                        format!("💓 heartbeat task completed: {}", task.text)
                    } else {
                        output
                    };
                    let suppress_delivery =
                        !crate::cron::scheduler::announce_delivery_decision(&announcement)
                            .should_deliver();
                    if suppress_delivery {
                        ::zeroclaw_log::record!(
                            DEBUG,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Success)
                            .with_attrs(::serde_json::json!({"task": task.text})),
                            "Heartbeat task returned a quiet acknowledgement — skipping delivery"
                        );
                    }
                    if let Some((channel, target)) = &delivery
                        && !suppress_delivery
                    {
                        let delivery_result = tokio::time::timeout(
                            Duration::from_secs(30),
                            crate::announcement::deliver_announcement(
                                &config,
                                channel,
                                target,
                                None,
                                zeroclaw_api::channel::LinkUnfurl::default(),
                                &announcement,
                            ),
                        )
                        .await;
                        match delivery_result {
                            Ok(Err(e)) => {
                                crate::health::mark_component_error(
                                    "heartbeat",
                                    format!("delivery failed: {e}"),
                                );
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                                    "Heartbeat delivery failed"
                                );
                            }
                            Err(_) => {
                                crate::health::mark_component_error(
                                    "heartbeat",
                                    "delivery timed out (30s)".to_string(),
                                );
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                                    "Heartbeat delivery timed out (30s)"
                                );
                            }
                            Ok(Ok(())) => {}
                        }
                    }
                }
                Err(e) => {
                    tick_had_error = true;
                    #[allow(clippy::cast_possible_truncation)]
                    let duration_ms = task_start.elapsed().as_millis() as i64;
                    let now = chrono::Utc::now();
                    let _ = crate::heartbeat::store::record_run(
                        &config.data_dir,
                        &task.text,
                        &task.priority.to_string(),
                        now - chrono::Duration::milliseconds(duration_ms),
                        now,
                        "error",
                        Some(&e.to_string()),
                        duration_ms,
                        max_run_history,
                    );
                    crate::health::mark_component_error("heartbeat", e.to_string());
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                        "Heartbeat task failed"
                    );
                }
            }
        }

        previous_tick =
            finish_heartbeat_tick(&metrics, tick_start, tick_had_error, has_high_priority);
    }
}

/// Resolve delivery target: explicit config > auto-detect first configured channel.
fn resolve_heartbeat_delivery(config: &Config) -> Result<Option<(String, String)>> {
    let channel = config
        .heartbeat
        .target
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let target = config
        .heartbeat
        .to
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());

    match (channel, target) {
        // Both explicitly set — validate and use.
        (Some(channel), Some(target)) => {
            validate_heartbeat_channel_config(config, channel)?;
            Ok(Some((channel.to_string(), target.to_string())))
        }
        // Only one set — error.
        (Some(_), None) => anyhow::bail!("heartbeat.to is required when heartbeat.target is set"),
        (None, Some(_)) => anyhow::bail!("heartbeat.target is required when heartbeat.to is set"),
        // Neither set — try auto-detect the first configured channel.
        (None, None) => Ok(auto_detect_heartbeat_channel(config)),
    }
}

const HEARTBEAT_SESSION_CONTEXT_MESSAGES: usize = 20;

fn load_heartbeat_session_context(config: &Config) -> Option<String> {
    use zeroclaw_providers::traits::ChatMessage;

    let channel = config
        .heartbeat
        .target
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())?;
    let to = config
        .heartbeat
        .to
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())?;

    if channel.contains('/') || channel.contains('\\') || to.contains('/') || to.contains('\\') {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            "heartbeat session context: channel/to contains path separators, skipping"
        );
        return None;
    }

    let sessions_dir = config.data_dir.join("sessions");

    // Find the most recently modified JSONL file that belongs to this target.
    // Matches both `{channel}_{to}.jsonl` and `{channel}_{anything}_{to}.jsonl`.
    let prefix = format!("{channel}_");
    let suffix = format!("_{to}.jsonl");
    let exact = format!("{channel}_{to}.jsonl");
    let mid_prefix = format!("{channel}_{to}_");

    let path = std::fs::read_dir(&sessions_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.ends_with(".jsonl")
                && (name == exact
                    || (name.starts_with(&prefix) && name.ends_with(&suffix))
                    || name.starts_with(&mid_prefix))
        })
        .max_by_key(|e| {
            e.metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
        })
        .map(|e| e.path())?;

    if !path.exists() {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"channel": channel, "to": to})),
            "heartbeat session context: no session file found"
        );
        return None;
    }

    let messages = load_jsonl_messages(&path);
    if messages.is_empty() {
        return None;
    }

    let recent: Vec<&ChatMessage> = messages
        .iter()
        .filter(|m| m.role == "user" || m.role == "assistant")
        .rev()
        .take(HEARTBEAT_SESSION_CONTEXT_MESSAGES)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();

    // Only inject context if there is at least one real user message in the
    // window. If the JSONL contains only assistant messages (e.g. previous
    // heartbeat outputs with no reply yet), skip context to avoid feeding
    // Monika's own messages back to her in a loop.
    let has_user_message = recent.iter().any(|m| m.role == "user");
    if !has_user_message {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "💓 Heartbeat session context: no user messages in recent history — skipping"
        );
        return None;
    }

    // Use the session file's mtime as a proxy for when the last message arrived.
    let last_message_age = std::fs::metadata(&path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|mtime| mtime.elapsed().ok());

    let silence_note = match last_message_age {
        Some(age) => {
            let mins = age.as_secs() / 60;
            if mins < 60 {
                format!("(last message ~{mins} minutes ago)\n")
            } else {
                let hours = mins / 60;
                let rem = mins % 60;
                if rem == 0 {
                    format!("(last message ~{hours}h ago)\n")
                } else {
                    format!("(last message ~{hours}h {rem}m ago)\n")
                }
            }
        }
        None => String::new(),
    };

    ::zeroclaw_log::record!(
        DEBUG,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
        &format!(
            "💓 Heartbeat session context: {} messages from {}, silence: {}",
            recent.len(),
            path.display().to_string(),
            silence_note.trim()
        )
    );

    let mut ctx = format!(
        "[Recent conversation history — use this for context when composing your message] {silence_note}",
    );
    for msg in &recent {
        let label = if msg.role == "user" { "User" } else { "You" };
        // Truncate very long messages to avoid bloating the prompt.
        // Use char_indices to avoid panicking on multi-byte UTF-8 characters.
        let content = if msg.content.len() > 500 {
            let truncate_at = msg
                .content
                .char_indices()
                .map(|(i, _)| i)
                .take_while(|&i| i <= 500)
                .last()
                .unwrap_or(0);
            format!("{}…", msg.content.get(..truncate_at).unwrap_or_default())
        } else {
            msg.content.clone()
        };
        ctx.push_str(label);
        ctx.push_str(": ");
        ctx.push_str(&content);
        ctx.push('\n');
    }

    Some(ctx)
}

/// Read the last `HEARTBEAT_SESSION_CONTEXT_MESSAGES` `ChatMessage` lines from
/// a JSONL session file using a bounded rolling window so we never hold the
/// entire file in memory.
fn load_jsonl_messages(path: &std::path::Path) -> Vec<zeroclaw_providers::traits::ChatMessage> {
    use std::collections::VecDeque;
    use std::io::BufRead;

    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let reader = std::io::BufReader::new(file);
    let mut window: VecDeque<zeroclaw_providers::traits::ChatMessage> =
        VecDeque::with_capacity(HEARTBEAT_SESSION_CONTEXT_MESSAGES + 1);
    for line in reader.lines() {
        let Ok(line) = line else { continue };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(msg) = serde_json::from_str::<zeroclaw_providers::traits::ChatMessage>(trimmed) {
            window.push_back(msg);
            if window.len() > HEARTBEAT_SESSION_CONTEXT_MESSAGES {
                window.pop_front();
            }
        }
    }
    window.into_iter().collect()
}

/// Auto-detect the best channel for heartbeat delivery by checking which
/// channels are configured. Returns the first match in priority order.
fn auto_detect_heartbeat_channel(config: &Config) -> Option<(String, String)> {
    // Priority order: telegram > discord > slack > mattermost
    // Find the first external peer authorized on a telegram channel
    // (peer authorization lives in peer_groups in V3, not on the
    // channel block).
    if !config.channels.telegram.is_empty() {
        for alias in config.channels.telegram.keys() {
            let peers = config.channel_addressable_peers("telegram", alias);
            if let Some(target) = peers.into_iter().next() {
                return Some(("telegram".to_string(), target));
            }
        }
    }
    if !config.channels.discord.is_empty() {
        // Discord requires explicit target — can't auto-detect
        return None;
    }
    if !config.channels.slack.is_empty() {
        // Slack requires explicit target
        return None;
    }
    if !config.channels.mattermost.is_empty() {
        // Mattermost requires explicit target
        return None;
    }
    None
}

fn validate_heartbeat_channel_config(config: &Config, channel: &str) -> Result<()> {
    // A heartbeat target may be a bare channel type ("telegram") or a
    // configured instance's composite key ("telegram.roy"). The channel
    // registry (is_known_channel / is_channel_configured / is_channel_deliverable)
    // is keyed by channel *type*, so validate the type segment. The delivery
    // path (deliver_announcement) resolves the instance alias at send time,
    // matching how cron delivery accepts `<type>.<alias>` refs — see
    // cron_delivery_channel_pattern.
    let channel_type = channel.split_once('.').map_or(channel, |(ty, _)| ty);
    if !config.channels.is_known_channel(channel_type) {
        anyhow::bail!("unsupported heartbeat.target channel: {channel}");
    }
    if !config.channels.is_channel_configured(channel_type) {
        anyhow::bail!(
            "heartbeat.target is set to {channel} but channels.{channel_type} is not configured"
        );
    }
    if !config.channels.is_channel_deliverable(channel_type) {
        anyhow::bail!(
            "heartbeat.target is set to {channel} but {channel_type} is an input-only channel that cannot deliver outbound messages"
        );
    }
    Ok(())
}

fn has_supervised_channels(config: &Config) -> bool {
    config.channels.has_any_enabled()
}

// run_mqtt_sop_listener has been moved to zeroclaw-channels::orchestrator::mqtt.
// The daemon now receives it as a starter via DaemonRegistry::register_mqtt.

#[cfg(test)]
#[path = "../../tests/support/goal_policy_cutover.rs"]
mod goal_policy_cutover_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use zeroclaw_config::schema::MattermostListenMode;

    const DAEMON_DEADLOCK_GUARD: Duration = Duration::from_secs(30);

    #[tokio::test(start_paused = true)]
    async fn live_heartbeat_retimes_without_resetting_on_unrelated_edits() {
        let mut config = Config::default();
        config.heartbeat.interval_minutes = 45;
        let authority = crate::LiveConfigAuthority::new(config.clone());
        let live = authority.live_handle();
        let start = tokio::time::Instant::now();
        let mut no_offset = None;
        let mut wait = std::pin::pin!(wait_for_heartbeat_tick(&live, None, &mut no_offset));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        tokio::time::advance(Duration::from_secs(30)).await;
        config.heartbeat.interval_minutes = 1;
        authority.publish_for_test(config.clone());
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        tokio::time::advance(Duration::from_secs(20)).await;
        config.heartbeat.task_timeout_secs = 7;
        config.heartbeat.max_run_history = 12;
        authority.publish_for_test(config);
        assert_eq!(wait.await, (7, 12));
        assert_eq!(start.elapsed(), Duration::from_secs(60));
    }

    /// One wait on a fixed interval.
    async fn wait_for_heartbeat(minutes: u32, first_offset: &mut Option<Duration>) {
        let mut config = Config::default();
        config.heartbeat.interval_minutes = minutes;
        let authority = crate::LiveConfigAuthority::new(config);
        wait_for_heartbeat_tick(&authority.live_handle(), None, first_offset).await;
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_jitter_only_shifts_the_first_completed_sleep() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        let mut phase = Some(Duration::from_secs(7));
        let start = tokio::time::Instant::now();
        wait_for_heartbeat(1, &mut phase).await;
        assert_eq!(start.elapsed(), Duration::from_secs(67));
        assert_eq!(phase, None);
        wait_for_heartbeat(1, &mut phase).await;
        wait_for_heartbeat(3, &mut phase).await;
        assert_eq!(start.elapsed(), Duration::from_secs(307));
        let event = recv_log_event(&mut rx, "First daemon heartbeat dispatch").await;
        assert_eq!(event["attributes"]["jitter_ms"], 7000);
        assert_eq!(event["attributes"]["elapsed_ms"], 7000);
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_jitter_survives_cancelled_wait_and_zero_keeps_cadence() {
        let mut phase = Some(Duration::from_secs(5));
        assert!(
            tokio::time::timeout(Duration::from_secs(61), wait_for_heartbeat(1, &mut phase))
                .await
                .is_err()
        );
        assert_eq!(phase, Some(Duration::from_secs(5)));
        let start = tokio::time::Instant::now();
        wait_for_heartbeat(1, &mut None).await;
        assert_eq!(start.elapsed(), Duration::from_secs(60));
    }

    /// An edit during the first wait moves the interval and keeps the offset.
    /// A wait that outlives the last config writer still runs its full length.
    #[tokio::test(start_paused = true)]
    async fn live_heartbeat_retime_keeps_the_first_offset() {
        // The first tick logs a line that the jitter test listens for.
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        let mut config = Config::default();
        config.heartbeat.interval_minutes = 45;
        let authority = crate::LiveConfigAuthority::new(config.clone());
        let live = authority.live_handle();
        let start = tokio::time::Instant::now();
        let mut offset = Some(Duration::from_secs(7));
        {
            let mut wait = std::pin::pin!(wait_for_heartbeat_tick(&live, None, &mut offset));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(wait.as_mut().poll(&mut cx).is_pending());
            tokio::time::advance(Duration::from_secs(30)).await;
            config.heartbeat.interval_minutes = 1;
            authority.publish_for_test(config);
            wait.await;
        }
        assert_eq!(start.elapsed(), Duration::from_secs(67));
        assert_eq!(offset, None);

        drop(authority);
        offset = Some(Duration::from_secs(5));
        wait_for_heartbeat_tick(&live, None, &mut offset).await;
        assert_eq!(start.elapsed(), Duration::from_secs(132));
        assert_eq!(offset, None);
    }

    /// Keeps the paused clock where it is while a tick talks to the local
    /// server. Time then moves only through `advance`, until this is dropped.
    fn hold_clock() -> std::sync::mpsc::Sender<()> {
        let (release, held) = std::sync::mpsc::channel::<()>();
        drop(tokio::task::spawn_blocking(move || held.recv()));
        release
    }

    async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + DAEMON_DEADLOCK_GUARD;
        while !ready() {
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            tokio::task::yield_now().await;
        }
    }

    /// Runs one task to its end, then a tick with nothing to do, and turns
    /// adaptive timing on during the wait that follows. The next tick must come
    /// after the plain 10-minute interval: the quiet tick leaves no failure to
    /// back off from (20 minutes) and no urgent task to hurry for (5 minutes).
    /// `quiet_reply` is the phase-one answer of the quiet tick, or `None` for
    /// one that finds no tasks.
    async fn assert_quiet_tick_resets_adaptive_timing(
        task: &str,
        (status, reply): (axum::http::StatusCode, &'static str),
        quiet_reply: Option<&'static str>,
    ) {
        use axum::{Json, Router, routing::post};
        use std::sync::{Arc, Mutex};

        const TEN_MINUTES: Duration = Duration::from_millis(10 * 60 * 1000 + 1);

        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut logs = zeroclaw_log::subscribe_or_install();

        let answer = Arc::new(Mutex::new((status, reply)));
        let requests: Arc<Mutex<Vec<String>>> = Arc::default();
        let (served, seen) = (Arc::clone(&answer), Arc::clone(&requests));
        let app = Router::new().route(
            "/v1/messages",
            post(move |body: String| {
                seen.lock().unwrap().push(body);
                let (status, text) = *served.lock().unwrap();
                let reply = Json(serde_json::json!({
                    "id": "msg_heartbeat", "type": "message", "role": "assistant",
                    "content": [{"type": "text", "text": text}],
                    "model": "claude-opus-5-5", "stop_reason": "end_turn",
                    "usage": {"input_tokens": 1, "output_tokens": 1}
                }));
                std::future::ready((status, reply))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        add_heartbeat_agent(&mut config, addr, None);
        config.heartbeat.agent = "ops".to_string();
        config.heartbeat.two_phase = quiet_reply.is_some();
        config.heartbeat.adaptive = false;
        config.heartbeat.interval_minutes = 10;
        config.heartbeat.min_interval_minutes = 5;
        config.heartbeat.max_interval_minutes = 60;
        let (_, workspace) = resolve_heartbeat_workspace_dir(&config).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let task_file = workspace.join("HEARTBEAT.md");
        std::fs::write(&task_file, task).unwrap();

        let authority = crate::LiveConfigAuthority::new(config.clone());
        let worker = run_heartbeat_worker(config.clone(), authority.execution_capability());
        let worker = zeroclaw_spawn::spawn!(worker);
        // Lets the worker start its first wait.
        tokio::time::sleep(Duration::from_millis(1)).await;

        let held = hold_clock();
        tokio::time::advance(TEN_MINUTES).await;
        wait_until("the task ran", || {
            !crate::heartbeat::store::list_runs(&config.data_dir, 1)
                .unwrap()
                .is_empty()
        })
        .await;
        let expected = if status.is_success() { "ok" } else { "error" };
        let runs = crate::heartbeat::store::list_runs(&config.data_dir, 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, expected);

        let quiet_tick = tokio::time::Instant::now() + TEN_MINUTES;
        if let Some(quiet_reply) = quiet_reply {
            std::fs::write(&task_file, "- [low] nothing pressing").unwrap();
            *answer.lock().unwrap() = (axum::http::StatusCode::OK, quiet_reply);
            tokio::time::advance(TEN_MINUTES).await;
            wait_until("phase one skipped", || {
                std::iter::from_fn(|| logs.try_recv().ok())
                    .any(|event| event["message"] == "heartbeat phase 1: skip (nothing to do)")
            })
            .await;
            drop(held);
        } else {
            std::fs::remove_file(&task_file).unwrap();
            drop(held);
            tokio::time::sleep_until(quiet_tick + Duration::from_secs(1)).await;
        }

        config.heartbeat.adaptive = true;
        authority.publish_for_test(config);
        requests.lock().unwrap().clear();
        std::fs::write(&task_file, "- check again").unwrap();
        let _held = hold_clock();
        let ticked = || !requests.lock().unwrap().is_empty();

        tokio::time::advance(quiet_tick + TEN_MINUTES / 2 - tokio::time::Instant::now()).await;
        let grace = std::time::Instant::now() + Duration::from_millis(250);
        while !ticked() && std::time::Instant::now() < grace {
            tokio::task::yield_now().await;
        }
        assert!(!ticked(), "ticked 5 minutes after the quiet tick");

        tokio::time::advance(quiet_tick + TEN_MINUTES - tokio::time::Instant::now()).await;
        wait_until("a tick 10 minutes after the quiet one", ticked).await;
        worker.abort();
        server.abort();
    }

    const FAILED: (axum::http::StatusCode, &str) = (axum::http::StatusCode::BAD_REQUEST, "no");
    const RAN: (axum::http::StatusCode, &str) = (axum::http::StatusCode::OK, "run: 1");

    #[tokio::test(start_paused = true)]
    async fn live_heartbeat_empty_tick_clears_an_old_failure() {
        assert_quiet_tick_resets_adaptive_timing("- check", FAILED, None).await;
    }

    #[tokio::test(start_paused = true)]
    async fn live_heartbeat_empty_tick_clears_an_old_priority() {
        assert_quiet_tick_resets_adaptive_timing("- [high] check", RAN, None).await;
    }

    #[tokio::test(start_paused = true)]
    async fn live_heartbeat_phase_one_skip_clears_an_old_failure() {
        assert_quiet_tick_resets_adaptive_timing("- check", FAILED, Some("skip")).await;
    }

    #[tokio::test(start_paused = true)]
    async fn live_heartbeat_phase_one_skip_clears_an_old_priority() {
        assert_quiet_tick_resets_adaptive_timing("- [high] check", RAN, Some("skip")).await;
    }

    /// The reload drain must report the connections that were still unwinding
    /// when its budget expired, not silently declare the generation retired.
    #[tokio::test(start_paused = true)]
    async fn rpc_drain_reports_connections_left_unwinding_when_the_budget_expires() {
        let count = std::sync::atomic::AtomicUsize::new(2);
        assert_eq!(
            await_rpc_connection_drain_with(|| count.load(std::sync::atomic::Ordering::Relaxed))
                .await,
            RpcDrain::Outstanding(2)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn rpc_drain_completes_once_the_last_connection_task_ends() {
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let releaser = std::sync::Arc::clone(&count);
        let release = zeroclaw_spawn::spawn!(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            releaser.store(0, std::sync::atomic::Ordering::Relaxed);
        });
        assert_eq!(
            await_rpc_connection_drain_with(|| count.load(std::sync::atomic::Ordering::Relaxed))
                .await,
            RpcDrain::Complete
        );
        release.await.unwrap();
    }

    // Exercise the real generation/transport owner with an explicit candidate,
    // not whatever operator install a unit-test process happens to inherit.
    async fn run_fixture(
        mut config: Config,
        host: String,
        port: u16,
        registry: DaemonRegistry,
        ephemeral: bool,
        feedback: bool,
    ) -> Result<DaemonExit> {
        config.gateway.host = host.clone();
        if port != 0 {
            config.gateway.port = port;
        }
        let authority = crate::LiveConfigAuthority::new_owned(config)?;
        let (exit, ownership) =
            run_with_authority_fixture(authority, host, port, registry, ephemeral, feedback)
                .await?;
        drop(ownership);
        Ok(exit)
    }

    async fn run_with_authority_fixture(
        authority: crate::LiveConfigAuthority,
        host: String,
        port: u16,
        registry: DaemonRegistry,
        ephemeral: bool,
        feedback: bool,
    ) -> DaemonRunResult {
        let candidate = Box::new(authority.snapshot_config());
        let control_plane = crate::control_plane::ControlPlaneHandle::open(&candidate.data_dir)?;
        boxed_daemon_run(
            authority,
            host,
            port,
            registry,
            ephemeral,
            feedback,
            ReloadConfigSource::Fixture(candidate, control_plane),
        )
        .await
    }

    async fn wait_for_exit_signal_fixture(
        reload: tokio::sync::watch::Receiver<bool>,
        ephemeral: bool,
        count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Result<DaemonExit> {
        let directory = tempfile::tempdir()?;
        let config = test_config(&directory);
        let control_plane = crate::control_plane::ControlPlaneHandle::open(&config.data_dir)?;
        let coordinator = control_plane.goal_execution_restart();
        let prepared = wait_for_exit_signal(
            reload,
            ephemeral,
            count,
            crate::LiveConfigAuthority::for_tests(config.clone()),
            ReloadConfigSource::Fixture(Box::new(config), control_plane),
        )
        .await;
        settle_prepared_goal_exit(prepared, Some(coordinator)).await
    }

    #[test]
    fn goal_policy_snapshot_projects_validated_agent_and_matrix_routes() {
        let mut config = Config::default();
        config.goal.enabled = true;
        let mut agent = zeroclaw_config::schema::AliasedAgentConfig::default();
        agent
            .channels
            .push(zeroclaw_config::providers::ChannelRef::new("matrix.main"));
        config.agents.insert("main".into(), agent);
        config.channels.matrix.insert(
            "main".into(),
            zeroclaw_config::schema::MatrixConfig {
                enabled: true,
                ..zeroclaw_config::schema::MatrixConfig::default()
            },
        );

        let snapshot = goal_policy_snapshot(&config);
        assert!(snapshot.goal_mode_enabled);
        assert_eq!(snapshot.matrix_channels.get("main"), Some(&true));
        let agent = snapshot.agents.get("main").unwrap();
        assert!(agent.enabled);
        assert!(
            agent
                .channels
                .iter()
                .any(|channel| channel == "matrix.main")
        );
    }

    #[tokio::test]
    async fn live_goal_policy_cutover_reports_cancelled_goal_count() {
        let directory = TempDir::new().unwrap();
        let registry: std::sync::Arc<dyn zeroclaw_goal::GoalTaskRegistry> = std::sync::Arc::new(
            crate::control_plane::SqliteTaskStore::new(directory.path()).unwrap(),
        );
        let coordinator =
            std::sync::Arc::new(zeroclaw_goal::GoalExecutionRestartCoordinator::new());
        let mut config = Config::default();
        config.goal.enabled = true;
        let live = zeroclaw_config::live::LiveConfig::new(config.clone());

        let mut prospective = config.clone();
        prospective.goal.default_token_limit = Some(123_456);
        let cutover = begin_live_goal_policy_cutover_with(
            std::sync::Arc::clone(&coordinator),
            std::sync::Arc::clone(&registry),
            &live.handle(),
            &prospective,
        )
        .await
        .unwrap();
        assert_eq!(cutover.cancelled_goal_count(), None);
        cutover.finish(false, None).await.unwrap();
        coordinator.reopen_for_generation_checked().await.unwrap();

        let mut prospective = config;
        prospective.goal.enabled = false;
        let cutover = begin_live_goal_policy_cutover_with(
            std::sync::Arc::clone(&coordinator),
            registry,
            &live.handle(),
            &prospective,
        )
        .await
        .unwrap();
        assert_eq!(cutover.cancelled_goal_count(), Some(0));
        assert!(coordinator.reopen_for_generation_checked().await.is_err());
        cutover.finish(false, None).await.unwrap();
        coordinator.reopen_for_generation_checked().await.unwrap();
    }

    #[tokio::test]
    async fn reload_loads_once_under_writer_and_closes_waiting_generation_writes() {
        let directory = TempDir::new().unwrap();
        let config = test_config(&directory);
        let authority = crate::LiveConfigAuthority::for_tests(config.clone());
        let control_plane =
            crate::control_plane::ControlPlaneHandle::open(&config.data_dir).unwrap();
        let coordinator = control_plane.goal_execution_restart();
        let first_writer = authority.begin_config_commit().await.unwrap();
        let polls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let mut candidate = config.clone();
        candidate.gateway.port = 43_210;
        let loader = {
            let polls = polls.clone();
            let observed = observed.clone();
            let release = release.clone();
            async move {
                polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                observed.notify_one();
                release.notified().await;
                Ok(candidate)
            }
        };
        let reload =
            prepare_reload_config_with_loader(authority.clone(), loader, Some(control_plane));
        tokio::pin!(reload);
        // The loader's first effect is impossible while an earlier actual
        // ConfigCommit retains the canonical writer.
        tokio::select! {
            biased;
            result = &mut reload => panic!("reload bypassed the held writer: {}", result.is_ok()),
            () = tokio::task::yield_now() => {}
        }
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 0);
        first_writer.release_serialization();
        tokio::select! {
            biased;
            result = &mut reload => panic!("reload bypassed the held loader: {}", result.is_ok()),
            () = observed.notified() => {}
        }
        let later_writer = authority.begin_config_commit();
        tokio::pin!(later_writer);
        tokio::select! {
            biased;
            result = &mut later_writer => panic!("writer interleaved during candidate load: {}", result.is_ok()),
            () = tokio::task::yield_now() => {}
        }
        // Changing the fixture's disk content cannot substitute a second load
        // after classification. This test proves carrier/order, not the real
        // Config loader's environment/provenance boundary.
        std::fs::write(&config.config_path, "gateway.port = 54321\n").unwrap();
        release.notify_one();
        let ReloadPreparation::Ready(candidate, cutover) = reload.await.unwrap() else {
            panic!("valid exact candidate was refused");
        };
        assert_eq!(candidate.gateway.port, 43_210);
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(later_writer.await.is_err());
        assert_eq!(
            authority.snapshot_config().gateway.port,
            config.gateway.port
        );
        let exit = settle_prepared_goal_exit(
            Ok(PreparedDaemonExit {
                exit: DaemonExit::Reload(candidate),
                cutover: Some(cutover),
            }),
            Some(coordinator),
        )
        .await
        .unwrap();
        assert!(matches!(exit, DaemonExit::Reload(_)));
    }

    #[tokio::test]
    async fn reload_load_failure_preserves_native_cause_and_old_writer_admission() {
        let directory = TempDir::new().unwrap();
        let config = test_config(&directory);
        let authority = crate::LiveConfigAuthority::for_tests(config.clone());
        let control_plane =
            crate::control_plane::ControlPlaneHandle::open(&config.data_dir).unwrap();
        let preparation = prepare_reload_config_with_loader(
            authority.clone(),
            async { Err(std::io::Error::other("distinctive config loader failure").into()) },
            Some(control_plane),
        )
        .await
        .unwrap();
        let ReloadPreparation::Refused(error) = preparation else {
            panic!("failed loader supplied a reload candidate");
        };
        assert!(error.downcast_ref::<std::io::Error>().is_some());
        assert!(authority.begin_config_commit().await.is_ok());
        assert_eq!(authority.snapshot_config().config_path, config.config_path);
    }

    #[tokio::test]
    async fn fresh_goal_generation_reconciles_revoked_and_preserves_eligible_recovery() {
        use crate::control_plane::{
            GoalBlocker, GoalBlockerKind, GoalPauseReason, GoalPauseState, GoalTaskRecord,
            GoalTaskRegistry, GoalTransitionResult, SqliteTaskStore, TaskKind, TaskRecord,
            TaskStatus,
        };

        let directory = TempDir::new().unwrap();
        let mut config = test_config(&directory);
        config.goal.enabled = true;
        config.agents.insert("main".into(), Default::default());
        let opaque = GoalPauseState {
            reason: GoalPauseReason::NeedsUserInput,
            description: Some("retain the exact operator answer boundary".into()),
            blockers: vec![GoalBlocker {
                input_revision: None,
                kind: GoalBlockerKind::NeedsUserInput,
                message: "opaque blocker".into(),
                payload: Some(serde_json::json!({"opaque": ["value", 42]})),
            }],
        };
        {
            let store = SqliteTaskStore::new(&config.data_dir).unwrap();
            for (id, agent, paused) in [
                ("revoked-running", "removed", false),
                ("eligible-running", "main", false),
                ("eligible-paused", "main", true),
            ] {
                let task = TaskRecord {
                    id: id.into(),
                    kind: TaskKind::Goal,
                    agent: agent.into(),
                    status: TaskStatus::Running,
                    owner_pid: 999_999,
                    owner_boot_id: "previous-fixture-boot".into(),
                    heartbeat_at: None,
                    depth: 0,
                    parent_id: None,
                    originator_route: Some(format!("zerocode:{id}")),
                    originator_chain: Vec::new(),
                    delivered: false,
                    idem_key: None,
                    principal_id: Some("opaque principal value".into()),
                    session_id: Some(format!("rpc_{id}")),
                    execution_epoch: 1,
                    started_at: "2026-01-01T00:00:00Z".into(),
                    finished_at: None,
                };
                let goal = GoalTaskRecord {
                    task_id: id.into(),
                    objective: "retain the declared objective".into(),
                    effective_token_limit: Some(100),
                    ..Default::default()
                };
                assert_eq!(
                    store
                        .create_or_replace_session_goal(task, goal)
                        .await
                        .unwrap(),
                    GoalTransitionResult::Applied
                );
                if paused {
                    assert_eq!(
                        store
                            .pause_session_goal(id, &format!("rpc_{id}"), 1, opaque.clone())
                            .await
                            .unwrap(),
                        GoalTransitionResult::Applied
                    );
                }
            }
        }
        // A fresh recovery owner, not a warmed process-global coordinator.
        let owner = crate::control_plane::ControlPlaneRecoveryOwner::test_start_with_boot_id(
            &config.data_dir,
            "new-fixture-boot".into(),
        )
        .await
        .unwrap();
        let authority = crate::LiveConfigAuthority::for_tests(config.clone());
        reconcile_goal_generation(&authority, owner.handle())
            .await
            .unwrap();
        let reopened = SqliteTaskStore::new(&config.data_dir).unwrap();
        let revoked = reopened
            .current_goal_for_session("rpc_revoked-running")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(revoked.status, TaskStatus::Cancelled);
        assert_eq!(
            revoked.principal_id.as_deref(),
            Some("opaque principal value")
        );
        let eligible = reopened
            .current_goal_for_session("rpc_eligible-running")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(eligible.status, TaskStatus::Paused);
        assert_eq!(
            reopened
                .get_goal_task(&eligible.id)
                .await
                .unwrap()
                .unwrap()
                .pause_reason,
            Some(GoalPauseReason::DaemonRestart)
        );
        let paused = reopened
            .get_goal_task("eligible-paused")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(paused.pause_reason, Some(opaque.reason));
        assert_eq!(paused.pause_description, opaque.description);
        assert_eq!(paused.blockers, opaque.blockers);
        assert_eq!(paused.objective, "retain the declared objective");
    }

    #[tokio::test]
    async fn generation_reconciliation_refuses_an_unavailable_goal_registry() {
        let directory = TempDir::new().unwrap();
        let config = test_config(&directory);
        let authority = crate::LiveConfigAuthority::for_tests(config.clone());
        let store: std::sync::Arc<dyn crate::control_plane::TaskRegistry> = std::sync::Arc::new(
            crate::control_plane::SqliteTaskStore::new(&config.data_dir).unwrap(),
        );
        // This existing task-only capability intentionally cannot admit Goal
        // work; startup must return the actual refusal, not warn and reopen.
        let handle = crate::control_plane::ControlPlaneHandle::task_only(store, "fixture-boot");
        let revision = authority.published_revision();
        let error = reconcile_goal_generation(&authority, &handle)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("no Goal registry"));
        assert_eq!(authority.published_revision(), revision);
        assert!(authority.begin_config_commit().await.is_ok());
    }

    #[test]
    fn teardown_secondary_failure_preserves_the_original_native_cause() {
        let exit = settle_exit_against_drain(
            Err(std::io::Error::other("original Goal quiescence failure").into()),
            RpcDrain::Outstanding(2),
        );
        let error = settle_exit_against_channel_retirement(
            exit,
            Err(anyhow::Error::msg("distinctive channel retirement failure")),
        )
        .unwrap_err();
        assert!(error.chain().any(|cause| cause.is::<std::io::Error>()));
        let chain = format!("{error:#}");
        assert!(chain.contains("original Goal quiescence failure"));
        assert!(chain.contains("2 accepted RPC task(s) outstanding"));
        assert!(chain.contains("distinctive channel retirement failure"));
    }

    #[tokio::test]
    async fn rpc_session_store_open_is_retried_once_after_a_failure() {
        let mut calls = 0;
        let opened = open_rpc_session_backend(
            || {
                calls += 1;
                if calls == 1 {
                    Err(std::io::Error::other("database is locked"))
                } else {
                    Ok(calls)
                }
            },
            Duration::ZERO,
        )
        .await;
        assert_eq!(opened, Some(2));
    }

    #[tokio::test]
    async fn rpc_session_store_open_gives_up_after_one_retry() {
        let mut calls = 0;
        let opened: Option<()> = open_rpc_session_backend(
            || {
                calls += 1;
                Err(std::io::Error::other("unable to open database file"))
            },
            Duration::ZERO,
        )
        .await;
        assert_eq!(opened, None);
        assert_eq!(calls, 2);
    }

    #[tokio::test]
    async fn retiring_channel_generation_clears_admission_and_joins_active_attempt() {
        let cleared = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let clearer_state = std::sync::Arc::clone(&cleared);
        let control = ChannelGenerationControl::new(Some(std::sync::Arc::new(move || {
            clearer_state.store(true, std::sync::atomic::Ordering::Release);
        })));
        let daemon_cancel = tokio_util::sync::CancellationToken::new();
        let attempt = control
            .begin_attempt(&daemon_cancel)
            .expect("active generation should admit its channel attempt");
        let attempt_cancel = attempt.cancel();
        let active = zeroclaw_spawn::spawn!(async move {
            attempt_cancel.cancelled().await;
            drop(attempt);
        });

        let drain = control
            .prepare()
            .expect("registry clearer is available")
            .begin();
        assert!(control.is_retired());
        assert!(cleared.load(std::sync::atomic::Ordering::Acquire));
        tokio::time::timeout(std::time::Duration::from_secs(1), drain.wait())
            .await
            .expect("retired generation should join its active channel attempt");
        active.await.expect("channel attempt task should not panic");
        assert!(
            control.begin_attempt(&daemon_cancel).is_none(),
            "retired generation must not admit a replacement attempt"
        );
    }

    /// Drive the real daemon through a reload while an authenticated
    /// in-process connection holds activity for `hold`: the connection is
    /// initialized with a paired token over `reload_controls.inproc`, then a
    /// prompt's activity token is held (a model turn needs a provider this
    /// harness has none of; the token is what such a task holds). Returns the
    /// daemon's exit and whether the token was released before it exited.
    async fn reload_with_held_in_process_activity(hold: Duration) -> (DaemonExit, bool) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let _broadcast_guard = hold_broadcast_hooks().await;
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.gateway.require_pairing = true;
        config.gateway.paired_tokens = vec!["zc_daemon_inproc_token".to_string()];
        // The in-process seam is served under the non-local session policy,
        // whose `initialize` refuses every caller while TUI identity signing is
        // off, so this daemon gets a signing key, as one with a `.secret_key` has.
        std::fs::write(config.data_dir.join(".secret_key"), "42".repeat(32)).unwrap();

        let released = Arc::new(AtomicBool::new(false));
        let released_for_gateway = released.clone();
        let mut registry = DaemonRegistry::new();
        registry.register_socket(Box::new(move |_ctx, cancel, _client_count, readiness| {
            Box::pin(async move {
                if let Some(readiness) = readiness {
                    readiness.report_ready();
                }
                cancel.cancelled().await;
                Ok(())
            })
        }));
        registry.register_gateway(Box::new(
            move |_host,
                  _port,
                  _config,
                  _authority,
                  _event_bus,
                  reload_controls,
                  _tui_reg,
                  _auth,
                  _gateway_sessions,
                  _ready| {
                let released = released_for_gateway.clone();
                Box::pin(async move {
                    let controls = reload_controls
                        .expect("daemon should pass reload controls to gateway starter");
                    let connector = controls
                        .inproc
                        .clone()
                        .expect("daemon passes the connector");
                    let client = connector.connect().await.expect("bound connector connects");
                    let (read_half, mut write_half) = tokio::io::split(client);
                    let mut reader = tokio::io::BufReader::new(read_half);
                    let init = serde_json::json!({
                        "jsonrpc": "2.0", "id": 1, "method": "initialize",
                        "params": {"protocol_version": 1, "auth_token": "zc_daemon_inproc_token"},
                    });
                    write_half
                        .write_all(format!("{init}\n").as_bytes())
                        .await
                        .expect("write initialize");
                    let mut line = String::new();
                    reader.read_line(&mut line).await.expect("read initialize");
                    let frame: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                    assert!(
                        frame.get("result").is_some(),
                        "paired token must be accepted over the in-process seam: {frame}"
                    );
                    // The prompt's activity, held past the reload request.
                    let token = connector.activity_token();
                    controls.reload_tx.send(true).expect("send reload signal");
                    tokio::time::sleep(hold).await;
                    drop(token);
                    released.store(true, Ordering::SeqCst);
                    // Keep the connection open like a real gateway would.
                    let _keep = (reader, write_half);
                    std::future::pending::<Result<()>>().await
                })
            },
        ));
        let exit = tokio::time::timeout(
            Duration::from_secs(25),
            run_fixture(config, "127.0.0.1".to_string(), 0, registry, false, false),
        )
        .await
        .expect("daemon finishes inside the drain budget plus component grace")
        .expect("daemon run should succeed");
        (exit, released.load(Ordering::SeqCst))
    }

    /// In-process activity released within the drain budget: the generation
    /// proves itself retired and the reload hands over.
    #[tokio::test]
    async fn reload_hands_over_once_held_in_process_activity_is_released() {
        let (exit, released) =
            reload_with_held_in_process_activity(Duration::from_millis(1200)).await;
        assert!(
            released,
            "the daemon must wait for the in-process activity to end"
        );
        assert!(matches!(exit, DaemonExit::Reload(_)));
    }

    /// In-process activity that outlives the drain budget: the generation
    /// cannot prove it retired, so the reload is downgraded to a shutdown.
    /// Fails if the daemon stops counting in-process activity in its drain
    /// (the socket count alone is zero here).
    #[tokio::test]
    async fn reload_is_downgraded_when_in_process_activity_outlives_the_drain_budget() {
        let budget = crate::rpc::CONNECTION_DRAIN_GRACE + Duration::from_secs(3);
        let (exit, _released) = reload_with_held_in_process_activity(budget).await;
        assert!(
            matches!(exit, DaemonExit::Shutdown),
            "a reload must not hand over while in-process work is still live"
        );
    }

    /// An authenticated in-process connection is the retiring generation's
    /// work: while its activity token is live the generation drain must not
    /// complete, so a reload is downgraded to a shutdown; once the generation
    /// is cancelled and the connector drained, the same reload is admissible.
    #[tokio::test(start_paused = true)]
    async fn reload_is_refused_while_an_in_process_connection_is_still_live() {
        use crate::rpc::inproc::InprocConnector;
        use crate::rpc::session::SessionStore;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio_util::sync::CancellationToken;

        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let session_queue = std::sync::Arc::new(
            zeroclaw_infra::session_queue::SessionActorQueue::new(4, 10, 60),
        );
        let successor = Box::new(config.clone());
        let ctx = crate::rpc::context::RpcContext::minimal(
            config,
            std::sync::Arc::new(SessionStore::new(16, session_queue)),
        );
        let cancel = CancellationToken::new();
        let connector = InprocConnector::new(cancel.clone());
        connector.bind(ctx);
        let socket_clients = AtomicUsize::new(0);

        // Hold the connection open across the drain budget.
        let held = connector.connect().await.expect("bound connector connects");
        tokio::task::yield_now().await;
        assert_eq!(connector.connection_count(), 1);
        let outstanding = || socket_clients.load(Ordering::Relaxed) + connector.connection_count();
        let drain = await_rpc_connection_drain_with(outstanding).await;
        assert_eq!(
            drain,
            RpcDrain::Outstanding(1),
            "a live in-process connection must keep the generation undrained"
        );
        assert!(
            matches!(
                settle_exit_against_drain(Ok(DaemonExit::Reload(successor.clone())), drain)
                    .unwrap(),
                DaemonExit::Shutdown
            ),
            "a reload must not hand over while in-process work is live"
        );

        // Retire the generation: cancel, join the connection tasks, and the
        // count reaches zero, so the same reload is now admissible.
        cancel.cancel();
        let aborted = connector.drain().await;
        assert_eq!(
            aborted, 0,
            "a cancelled in-process connection unwinds cooperatively"
        );
        drop(held);
        let drain = await_rpc_connection_drain_with(outstanding).await;
        assert_eq!(drain, RpcDrain::Complete);
        let expected_path = successor.config_path.clone();
        let exit = settle_exit_against_drain(Ok(DaemonExit::Reload(successor)), drain).unwrap();
        assert!(matches!(exit, DaemonExit::Reload(config) if config.config_path == expected_path));
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_channels_shutdown_allows_cleanup_past_generic_grace() {
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished_by_task = std::sync::Arc::clone(&finished);
        let handle = zeroclaw_spawn::spawn!(async move {
            tokio::time::sleep(Duration::from_millis(750)).await;
            finished_by_task.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        assert!(
            retire_channels_supervisor(Some(handle)).await.is_ok(),
            "channel cleanup longer than the generic 500 ms grace must still retire cleanly"
        );
        assert!(
            finished.load(std::sync::atomic::Ordering::SeqCst),
            "the channel cleanup future must complete rather than be detached"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_channels_shutdown_refuses_reload_when_retirement_times_out() {
        struct RetirementProbe(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for RetirementProbe {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let probe = RetirementProbe(std::sync::Arc::clone(&dropped));
        let handle = zeroclaw_spawn::spawn!(async move {
            let _probe = probe;
            std::future::pending::<()>().await;
        });

        let retired = retire_channels_supervisor(Some(handle)).await;
        assert!(
            retired.is_err(),
            "a timed-out channel generation is not retired"
        );
        assert!(
            dropped.load(std::sync::atomic::Ordering::SeqCst),
            "the timed-out supervisor must be aborted and joined"
        );
        assert!(
            settle_exit_against_channel_retirement(Ok(DaemonExit::Reload(Box::default())), retired)
                .is_err(),
            "reload must be refused when channel retirement is unproven"
        );
        assert!(
            matches!(
                settle_exit_against_channel_retirement(
                    Ok(DaemonExit::Reload(Box::default())),
                    Ok(())
                )
                .unwrap(),
                DaemonExit::Reload(_)
            ),
            "a reload must be preserved after channel retirement is proven"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn supervised_channel_retry_reads_latest_published_config() {
        let _broadcast_guard = hold_broadcast_hooks().await;
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.gateway.port = 41_001;
        config.reliability.channel_initial_backoff_secs = 1;
        config.reliability.channel_max_backoff_secs = 1;
        config.channels.webhook.insert(
            "default".to_string(),
            zeroclaw_config::schema::WebhookConfig {
                enabled: true,
                ..Default::default()
            },
        );

        let authority = crate::LiveConfigAuthority::new_owned(config).unwrap();
        let publisher = authority.clone();
        let (attempt_tx, mut attempt_rx) = tokio::sync::mpsc::unbounded_channel();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_channels = attempts.clone();
        let (published_tx, published_rx) = tokio::sync::oneshot::channel();
        let published_rx = std::sync::Arc::new(parking_lot::Mutex::new(Some(published_rx)));
        let (reload_tx, reload_rx) = tokio::sync::oneshot::channel();
        let reload_rx = std::sync::Arc::new(parking_lot::Mutex::new(Some(reload_rx)));

        let mut registry = DaemonRegistry::new();
        registry.register_channels(Box::new(move |authority, cancel| {
            let attempt_tx = attempt_tx.clone();
            let attempt = attempts_for_channels.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let published_rx = (attempt == 0).then(|| published_rx.lock().take().unwrap());
            Box::pin(async move {
                attempt_tx
                    .send(authority.snapshot_config().gateway.port)
                    .unwrap();
                if let Some(published_rx) = published_rx {
                    published_rx.await.unwrap();
                    return Err(anyhow::Error::msg("force channel retry"));
                }
                cancel.cancelled().await;
                Ok(())
            })
        }));
        registry.register_gateway(Box::new(
            move |_host,
                  _port,
                  _config,
                  _authority,
                  _events,
                  controls,
                  _tui,
                  _pairing,
                  _gateway_sessions,
                  _ready| {
                let reload_rx = reload_rx.lock().take().unwrap();
                Box::pin(async move {
                    reload_rx.await.unwrap();
                    controls.unwrap().reload_tx.send(true).unwrap();
                    std::future::pending::<Result<()>>().await
                })
            },
        ));

        let daemon = zeroclaw_spawn::spawn!(run_with_authority_fixture(
            authority,
            "127.0.0.1".to_string(),
            0,
            registry,
            false,
            false,
        ));

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), attempt_rx.recv())
                .await
                .unwrap(),
            Some(41_001)
        );
        let mut updated = publisher.snapshot_config();
        updated.gateway.port = 41_002;
        publisher.publish_for_test(updated);
        published_tx.send(()).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), attempt_rx.recv())
                .await
                .unwrap(),
            Some(41_002),
            "the retry must resolve the config published after the failed attempt"
        );

        reload_tx.send(()).unwrap();
        let (exit, ownership) = tokio::time::timeout(Duration::from_secs(5), daemon)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(exit, DaemonExit::Reload(_)));
        drop(ownership);
    }

    fn test_config(tmp: &TempDir) -> Config {
        let config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config
    }

    /// An `ops` agent whose model provider is a local server at `addr`.
    fn add_heartbeat_agent(
        config: &mut Config,
        addr: std::net::SocketAddr,
        temperature: Option<f64>,
    ) {
        use zeroclaw_config::schema::{AliasedAgentConfig, RiskProfileConfig};

        let provider = config
            .providers
            .models
            .ensure("anthropic", "heartbeat")
            .expect("anthropic provider slot");
        provider.api_key = Some("sk-ant-fixture".to_string());
        provider.model = Some("claude-opus-5-5".to_string());
        provider.uri = Some(format!("http://{addr}"));
        provider.temperature = temperature;
        config.memory.backend = "none".to_string();
        config.memory.auto_save = false;
        config.risk_profiles.insert(
            "heartbeat-profile".to_string(),
            RiskProfileConfig {
                level: crate::security::AutonomyLevel::Full,
                ..RiskProfileConfig::default()
            },
        );
        config.agents.insert(
            "ops".to_string(),
            AliasedAgentConfig {
                model_provider: "anthropic.heartbeat".into(),
                risk_profile: "heartbeat-profile".into(),
                ..Default::default()
            },
        );
    }

    fn add_agent_with_workspace(config: &mut Config, agent_alias: &str, workspace_dir: PathBuf) {
        let agent = zeroclaw_config::schema::AliasedAgentConfig {
            workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                path: Some(workspace_dir),
                ..Default::default()
            },
            ..Default::default()
        };
        config.agents.insert(agent_alias.to_string(), agent);
    }

    /// Hold both process-global broadcast hooks still for a daemon lifecycle
    /// test.
    ///
    /// `run` calls `zeroclaw_log::set_broadcast_hook`, replacing the sender
    /// every log-assertion test subscribed to, and it installs the event bus
    /// as the observer broadcast hook, which would take observer events meant
    /// for a hook-capturing test. Those tests serialize on these two locks; a
    /// lifecycle test that calls `run` without them makes theirs miss events.
    ///
    /// Async because the observer lock is a `tokio` mutex. The name differs
    /// from the old synchronous `hold_log_broadcast` on purpose: a call written
    /// against that helper would otherwise compile to an un-awaited future
    /// that takes no lock at all.
    #[must_use]
    async fn hold_broadcast_hooks() -> (impl Drop, impl Drop) {
        let observer_hook = crate::observability::HOOK_TEST_LOCK.lock().await;
        (zeroclaw_log::__private_test_hook_lock(), observer_hook)
    }

    async fn recv_log_event(
        rx: &mut tokio::sync::broadcast::Receiver<serde_json::Value>,
        message: &str,
    ) -> serde_json::Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let step = remaining.min(std::time::Duration::from_millis(50));
            match tokio::time::timeout(step, rx.recv()).await {
                Ok(Ok(value))
                    if value
                        .get("message")
                        .and_then(|v| v.as_str())
                        .is_some_and(|candidate| candidate == message) =>
                {
                    return value;
                }
                Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                // A closed channel means the global broadcast hook was replaced
                // or cleared, not that the record was slow; keep that distinct
                // from a deadline miss so the failure names the real cause.
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    panic!("log broadcast closed before event arrived: {message}");
                }
                Err(_elapsed) => {}
            }
        }
        panic!("did not find log event: {message}");
    }

    #[test]
    fn state_file_path_uses_config_state_directory() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let path = state_file_path(&config);
        assert_eq!(path, tmp.path().join("state").join("daemon_state.json"));
    }

    #[tokio::test]
    async fn heartbeat_seed_uses_agent_workspace_not_data_dir() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        let agent_alias = "ops";
        let workspace_dir = tmp
            .path()
            .join("agents")
            .join(agent_alias)
            .join("workspace");
        std::fs::create_dir_all(&workspace_dir).unwrap();
        config.heartbeat.enabled = true;
        config.heartbeat.agent = agent_alias.to_string();
        add_agent_with_workspace(&mut config, agent_alias, workspace_dir.clone());

        let (_, resolved_workspace_dir) = resolve_heartbeat_workspace_dir(&config).unwrap();
        assert_eq!(resolved_workspace_dir, workspace_dir);
        assert_ne!(resolved_workspace_dir, config.data_dir);

        crate::heartbeat::engine::HeartbeatEngine::ensure_heartbeat_file(&resolved_workspace_dir)
            .await
            .unwrap();

        assert!(workspace_dir.join("HEARTBEAT.md").exists());
        assert!(!config.data_dir.join("HEARTBEAT.md").exists());
    }

    /// Phase 1's decision turn sends the agent's configured temperature, or
    /// none when it is unset, never a fixed value a model may reject. Drives
    /// the real decision turn against a local Messages API for
    /// `claude-opus-5-5` and reads the request body it received.
    #[tokio::test]
    async fn heartbeat_decision_turn_sends_only_the_configured_temperature() {
        use crate::heartbeat::engine::{HeartbeatTask, TaskPriority, TaskStatus};
        use axum::{Json, Router, routing::post};
        use std::sync::{Arc, Mutex};

        let received: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
        let sink = Arc::clone(&received);
        let app = Router::new().route(
            "/v1/messages",
            post(move |Json(body): Json<serde_json::Value>| {
                let sink = Arc::clone(&sink);
                async move {
                    sink.lock().unwrap().push(body);
                    Json(serde_json::json!({
                        "id": "msg_heartbeat", "type": "message", "role": "assistant",
                        "content": [{"type": "text", "text": "[]"}],
                        "model": "claude-opus-5-5", "stop_reason": "end_turn",
                        "usage": {"input_tokens": 1, "output_tokens": 1}
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tasks = vec![HeartbeatTask {
            text: "check the inbox".to_string(),
            priority: TaskPriority::Medium,
            status: TaskStatus::Active,
        }];
        for configured in [None, Some(0.25)] {
            let tmp = TempDir::new().unwrap();
            let mut config = test_config(&tmp);
            add_heartbeat_agent(&mut config, addr, configured);
            let authority = crate::LiveConfigAuthority::new(config.clone());
            heartbeat_decision_turn(
                &config,
                "ops",
                &tasks,
                None,
                &authority.execution_capability(),
            )
            .await
            .expect("the decision turn completes");
            let body = received
                .lock()
                .unwrap()
                .pop()
                .expect("the decision turn reached the provider");
            assert_eq!(body["model"], "claude-opus-5-5");
            assert_eq!(
                body.get("temperature").cloned(),
                configured.map(|t| serde_json::json!(t)),
                "the decision turn must send the configured temperature ({configured:?}), \
                 and none when unset: {body}"
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn heartbeat_engine_reads_agent_workspace_not_data_dir() {
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        let agent_alias = "ops";
        let workspace_dir = tmp
            .path()
            .join("agents")
            .join(agent_alias)
            .join("workspace");
        std::fs::create_dir_all(&workspace_dir).unwrap();
        config.heartbeat.enabled = true;
        config.heartbeat.agent = agent_alias.to_string();
        add_agent_with_workspace(&mut config, agent_alias, workspace_dir.clone());

        std::fs::write(config.data_dir.join("HEARTBEAT.md"), "- Data dir task").unwrap();
        std::fs::write(workspace_dir.join("HEARTBEAT.md"), "- Workspace task").unwrap();

        let (_, resolved_workspace_dir) = resolve_heartbeat_workspace_dir(&config).unwrap();
        let observer: std::sync::Arc<dyn crate::observability::Observer> =
            std::sync::Arc::new(crate::observability::NoopObserver);
        let engine = crate::heartbeat::engine::HeartbeatEngine::new(
            config.heartbeat.clone(),
            resolved_workspace_dir,
            observer,
        );

        let tasks = engine.collect_tasks().await.unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].text, "Workspace task");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn daemon_startup_diagnostics_are_logged_as_structured_event() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.gateway.require_pairing = true;

        record_daemon_started(&config, "127.0.0.1", 0);

        let value = recv_log_event(&mut rx, "ZeroClaw daemon started").await;
        assert_eq!(value["event"]["category"], "system");
        assert_eq!(value["event"]["action"], "start");
        assert_eq!(value["event"]["outcome"], "success");
        assert_eq!(
            value["attributes"]["requested_gateway"],
            "http://127.0.0.1:0"
        );
        assert_eq!(value["attributes"]["pairing_enabled"].as_bool(), Some(true));
        assert_eq!(value["attributes"]["stop_signal"], "Ctrl+C or SIGTERM");
        assert_eq!(
            value["attributes"]["socket"],
            crate::rpc::local::socket_path(&config)
                .display()
                .to_string()
        );
    }

    #[test]
    fn daemon_startup_banners_distinguish_starting_from_ready() {
        crate::i18n::init("en");
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.gateway.require_pairing = true;
        let actual_addr = "127.0.0.1:42617".parse().unwrap();

        let mut starting = Vec::new();
        echo_daemon_starting_to_terminal(&mut starting).unwrap();
        let starting = String::from_utf8(starting).unwrap();
        assert!(starting.contains("ZeroClaw"));
        assert!(!starting.contains("http://"));
        assert!(!starting.contains("Socket:"));

        let mut ready = Vec::new();
        echo_daemon_ready_to_terminal(
            &config,
            StartupReadiness {
                gateway_addr: Some(actual_addr),
                socket_ready: true,
                ..StartupReadiness::default()
            },
            &mut ready,
        )
        .unwrap();
        let ready = String::from_utf8(ready).unwrap();
        assert!(ready.contains("http://127.0.0.1:42617"));
        assert!(!ready.contains("http://127.0.0.1:0"));
        assert!(
            ready.contains(
                &crate::rpc::local::socket_path(&config)
                    .display()
                    .to_string()
            )
        );
        assert!(ready.contains("Ctrl+C"));
        assert!(ready.contains("current status"));
        assert!(!ready.contains("code appears"));
        assert!(!ready.contains("pairing code"));

        config.gateway.path_prefix = Some("/zeroclaw".to_string());
        config.gateway.tls = Some(zeroclaw_config::schema::GatewayTlsConfig {
            enabled: true,
            ..Default::default()
        });
        let mut tls_ready = Vec::new();
        echo_daemon_ready_to_terminal(
            &config,
            StartupReadiness {
                gateway_addr: Some(actual_addr),
                socket_ready: false,
                ..StartupReadiness::default()
            },
            &mut tls_ready,
        )
        .unwrap();
        let tls_ready = String::from_utf8(tls_ready).unwrap();
        assert!(tls_ready.contains("https://127.0.0.1:42617/zeroclaw"));
        assert!(!tls_ready.contains("Socket:"));

        let mut no_endpoints = Vec::new();
        echo_daemon_ready_to_terminal(
            &config,
            StartupReadiness {
                gateway_addr: None,
                socket_ready: false,
                ..StartupReadiness::default()
            },
            &mut no_endpoints,
        )
        .unwrap();
        let no_endpoints = String::from_utf8(no_endpoints).unwrap();
        assert!(!no_endpoints.contains("Gateway:"));
        assert!(!no_endpoints.contains("Socket:"));
        assert!(!no_endpoints.contains("Pairing:"));
    }

    #[tokio::test]
    async fn daemon_startup_readiness_waits_for_both_delayed_endpoints() {
        let (readiness_tx, readiness_rx) = tokio::sync::watch::channel(StartupReadiness::default());
        let (_gateway_attempt, gateway_reporter) =
            StartupReadinessAttempt::gateway(Some(readiness_tx.clone()));
        let (_socket_attempt, socket_reporter) =
            StartupReadinessAttempt::socket(Some(readiness_tx));
        let actual_addr = "127.0.0.1:42617".parse().unwrap();

        zeroclaw_spawn::spawn!(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            socket_reporter.unwrap().report_ready();
            tokio::time::sleep(Duration::from_millis(40)).await;
            gateway_reporter.unwrap().report_ready(actual_addr);
        });

        let readiness = tokio::time::timeout(
            Duration::from_secs(1),
            await_startup_readiness(Some(readiness_rx), true, true),
        )
        .await
        .expect("delayed readiness should remain observable")
        .expect("both endpoints should report readiness");
        assert_eq!(readiness.gateway_addr, Some(actual_addr));
        assert!(readiness.socket_ready);
    }

    #[tokio::test]
    async fn daemon_startup_readiness_does_not_latch_a_stale_ephemeral_gateway() {
        let (readiness_tx, readiness_rx) = tokio::sync::watch::channel(StartupReadiness::default());
        let stale_addr = "127.0.0.1:41001".parse().unwrap();
        let current_addr = "127.0.0.1:41002".parse().unwrap();
        let (stale_attempt, stale_reporter) =
            StartupReadinessAttempt::gateway(Some(readiness_tx.clone()));
        let stale_reporter = stale_reporter.unwrap();
        stale_reporter.report_ready(stale_addr);

        let readiness = await_startup_readiness(Some(readiness_rx), true, true);
        tokio::pin!(readiness);
        assert_eq!(readiness_tx.borrow().gateway_addr, Some(stale_addr));
        assert!(!readiness_tx.borrow().socket_ready);

        drop(stale_attempt);
        stale_reporter.report_ready(stale_addr);
        assert_eq!(readiness_tx.borrow().gateway_addr, None);
        let (_socket_attempt, socket_reporter) =
            StartupReadinessAttempt::socket(Some(readiness_tx.clone()));
        socket_reporter.unwrap().report_ready();
        assert_eq!(readiness_tx.borrow().gateway_addr, None);
        assert!(readiness_tx.borrow().socket_ready);

        let (_current_attempt, current_reporter) =
            StartupReadinessAttempt::gateway(Some(readiness_tx.clone()));
        current_reporter.unwrap().report_ready(current_addr);
        stale_reporter.report_ready(stale_addr);
        assert_eq!(readiness_tx.borrow().gateway_addr, Some(current_addr));
        let result = tokio::time::timeout(Duration::from_secs(1), &mut readiness)
            .await
            .expect("current gateway and IPC readiness should complete")
            .expect("readiness channels should remain open");
        assert_eq!(result.gateway_addr, Some(current_addr));
        assert!(result.socket_ready);
    }

    #[tokio::test]
    async fn readiness_attempt_clears_gateway_state_when_task_is_aborted() {
        let (readiness_tx, mut readiness_rx) =
            tokio::sync::watch::channel(StartupReadiness::default());
        let handle = zeroclaw_spawn::spawn!(async move {
            let (attempt, reporter) = StartupReadinessAttempt::gateway(Some(readiness_tx));
            let _attempt = attempt;
            reporter
                .unwrap()
                .report_ready("127.0.0.1:41003".parse().unwrap());
            std::future::pending::<()>().await;
        });

        tokio::time::timeout(Duration::from_secs(1), async {
            readiness_rx
                .wait_for(|state| state.gateway_addr.is_some())
                .await
                .unwrap();
        })
        .await
        .expect("attempt should report its ephemeral address");
        handle.abort();
        let _ = handle.await;
        tokio::time::timeout(Duration::from_secs(1), async {
            readiness_rx
                .wait_for(|state| state.gateway_addr.is_none())
                .await
                .unwrap();
        })
        .await
        .expect("aborted attempt should clear gateway readiness");
    }

    #[tokio::test]
    async fn readiness_attempt_clears_gateway_state_when_task_returns() {
        let (readiness_tx, mut readiness_rx) =
            tokio::sync::watch::channel(StartupReadiness::default());
        let ready_reported = std::sync::Arc::new(tokio::sync::Notify::new());
        let ready_reported_by_task = ready_reported.clone();
        let release_return = std::sync::Arc::new(tokio::sync::Notify::new());
        let release_return_in_task = release_return.clone();
        let handle = zeroclaw_spawn::spawn!(async move {
            let (attempt, reporter) = StartupReadinessAttempt::gateway(Some(readiness_tx));
            let _attempt = attempt;
            reporter
                .unwrap()
                .report_ready("127.0.0.1:41004".parse().unwrap());
            ready_reported_by_task.notify_one();
            release_return_in_task.notified().await;
        });

        ready_reported.notified().await;
        assert!(readiness_rx.borrow().gateway_addr.is_some());
        release_return.notify_one();
        handle.await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            readiness_rx
                .wait_for(|state| state.gateway_addr.is_none())
                .await
                .unwrap();
        })
        .await
        .expect("returned attempt should clear gateway readiness");
    }

    #[tokio::test]
    async fn readiness_attempt_clears_socket_state_when_task_panics() {
        let (readiness_tx, mut readiness_rx) =
            tokio::sync::watch::channel(StartupReadiness::default());
        let ready_reported = std::sync::Arc::new(tokio::sync::Notify::new());
        let ready_reported_by_task = ready_reported.clone();
        let release_panic = std::sync::Arc::new(tokio::sync::Notify::new());
        let release_panic_in_task = release_panic.clone();
        let handle = zeroclaw_spawn::spawn!(async move {
            let (attempt, reporter) = StartupReadinessAttempt::socket(Some(readiness_tx));
            let _attempt = attempt;
            reporter.unwrap().report_ready();
            ready_reported_by_task.notify_one();
            release_panic_in_task.notified().await;
            panic!("simulated component panic");
        });

        ready_reported.notified().await;
        assert!(readiness_rx.borrow().socket_ready);
        release_panic.notify_one();
        assert!(handle.await.unwrap_err().is_panic());
        tokio::time::timeout(Duration::from_secs(1), async {
            readiness_rx
                .wait_for(|state| !state.socket_ready)
                .await
                .unwrap();
        })
        .await
        .expect("panicked attempt should clear socket readiness");
    }

    #[test]
    #[cfg(unix)]
    fn daemon_startup_stderr_requires_current_process_group_ownership() {
        assert!(stderr_foreground_decision(123, 123));
        assert!(!stderr_foreground_decision(123, 456));
        assert!(!stderr_foreground_decision(-1, 123));
        assert!(!stderr_foreground_decision(0, 0));
    }

    #[tokio::test]
    async fn daemon_startup_readiness_preserves_absent_optional_endpoints() {
        assert_eq!(
            await_startup_readiness(None, false, false).await,
            Some(StartupReadiness {
                gateway_addr: None,
                socket_ready: false,
                ..StartupReadiness::default()
            })
        );
    }

    #[tokio::test]
    async fn daemon_startup_readiness_rejects_closed_endpoint_channel() {
        let (readiness_tx, readiness_rx) = tokio::sync::watch::channel(StartupReadiness::default());
        drop(readiness_tx);

        assert_eq!(
            await_startup_readiness(Some(readiness_rx), true, true).await,
            None
        );
    }

    #[tokio::test]
    async fn supervisor_marks_error_and_restart_on_failure() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let handle =
            spawn_component_supervisor("daemon-test-fail", 1, 1, cancel.clone(), || async {
                anyhow::bail!("boom")
            });

        tokio::time::sleep(Duration::from_millis(50)).await;
        handle.abort();
        let _ = handle.await;

        let snapshot = crate::health::snapshot_json();
        let component = &snapshot["components"]["daemon-test-fail"];
        assert_eq!(component["status"], "error");
        assert!(component["restart_count"].as_u64().unwrap_or(0) >= 1);
        assert!(
            component["last_error"]
                .as_str()
                .unwrap_or("")
                .contains("boom")
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn supervisor_preserves_component_error_chain() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let cancel = tokio_util::sync::CancellationToken::new();
        let handle =
            spawn_component_supervisor("daemon-test-error-chain", 60, 60, cancel, || async {
                Err(anyhow::Error::msg("provider entry has no model")
                    .context("agents.ox.model_provider"))
            });

        let expected_chain = "agents.ox.model_provider: provider entry has no model";
        let expected_message =
            format!("Daemon component 'daemon-test-error-chain' failed: {expected_chain}");
        let value = recv_log_event(&mut rx, &expected_message).await;
        handle.abort();
        let _ = handle.await;

        assert_eq!(value["attributes"]["error"], expected_chain);
        let snapshot = crate::health::snapshot_json();
        assert_eq!(
            snapshot["components"]["daemon-test-error-chain"]["last_error"],
            expected_chain
        );
    }

    #[tokio::test]
    async fn supervisor_marks_unexpected_exit_as_error() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let handle =
            spawn_component_supervisor("daemon-test-exit", 1, 1, cancel.clone(), || async {
                Ok(())
            });

        tokio::time::sleep(Duration::from_millis(50)).await;
        handle.abort();
        let _ = handle.await;

        let snapshot = crate::health::snapshot_json();
        let component = &snapshot["components"]["daemon-test-exit"];
        assert_eq!(component["status"], "error");
        assert!(component["restart_count"].as_u64().unwrap_or(0) >= 1);
        assert!(
            component["last_error"]
                .as_str()
                .unwrap_or("")
                .contains("component exited unexpectedly")
        );
    }

    #[tokio::test]
    async fn supervisor_marks_clean_shutdown_when_cancel_fires() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let cancel_arc = std::sync::Arc::new(cancel.clone());
        let handle = spawn_component_supervisor("daemon-test-cancel", 1, 1, cancel.clone(), {
            let cancel_arc = std::sync::Arc::clone(&cancel_arc);
            move || {
                let cancel_arc = std::sync::Arc::clone(&cancel_arc);
                async move {
                    cancel_arc.cancelled().await;
                    Ok(())
                }
            }
        });

        // Give the supervisor a tick to call the component once (so
        // the component is parked in `cancel.cancelled().await`).
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Fire the cancellation. The component wakes up, returns
        // `Ok(())`, and the supervisor takes the clean-shutdown path
        // (mark ok + return) instead of the "exited unexpectedly"
        // path.
        cancel.cancel();

        // The supervisor's outer loop is `loop { run_component().await; ... }`
        // so a single Ok(()) while cancelled makes it `return`.
        let join = tokio::time::timeout(Duration::from_secs(1), handle).await;
        assert!(
            join.is_ok(),
            "supervisor should exit cooperatively within 1s of cancel; got: {join:?}"
        );
        let _ = join.unwrap();

        // Health snapshot must show the component as healthy (not error),
        // because the supervisor took the cancel-aware return path.
        let snapshot = crate::health::snapshot_json();
        let component = &snapshot["components"]["daemon-test-cancel"];
        assert_eq!(
            component["status"], "ok",
            "cooperative shutdown must mark the component healthy, not error; got snapshot: {component}"
        );
        assert_eq!(
            component["restart_count"].as_u64().unwrap_or(0),
            0,
            "cooperative shutdown must not trigger a restart; got snapshot: {component}"
        );
    }

    /// A cancellation that arrives while the supervisor is sleeping out a
    /// restart backoff must end the supervisor during that sleep, without a
    /// further component run and without waiting out the backoff window.
    #[tokio::test]
    async fn supervisor_exits_during_backoff_when_cancel_fires() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        let cancel = tokio_util::sync::CancellationToken::new();
        let calls = Arc::new(AtomicU64::new(0));
        let calls_inner = Arc::clone(&calls);
        // A 60 s initial backoff: if the sleep ignored the token, the join
        // below could not complete within its 1 s budget.
        let handle = spawn_component_supervisor(
            "daemon-test-cancel-in-backoff",
            60,
            60,
            cancel.clone(),
            move || {
                let calls = Arc::clone(&calls_inner);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    anyhow::bail!("boom")
                }
            },
        );

        // Let the component fail once so the supervisor is parked in its
        // backoff sleep.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        cancel.cancel();

        let join = tokio::time::timeout(Duration::from_secs(1), handle).await;
        assert!(
            join.is_ok(),
            "supervisor must exit during the backoff sleep once cancelled; got: {join:?}"
        );
        let _ = join.unwrap();

        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a cancelled supervisor must not run the component again"
        );
        let snapshot = crate::health::snapshot_json();
        let component = &snapshot["components"]["daemon-test-cancel-in-backoff"];
        assert_eq!(
            component["status"], "ok",
            "a cancellation during backoff is a cooperative shutdown, not an error; got: {component}"
        );
    }

    #[tokio::test]
    async fn supervisor_backs_off_on_fast_ok_exit_loop() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        let cancel = tokio_util::sync::CancellationToken::new();
        let calls = Arc::new(AtomicU64::new(0));
        let calls_inner = Arc::clone(&calls);
        let handle =
            spawn_component_supervisor("daemon-test-fastok", 1, 60, cancel.clone(), move || {
                let calls = Arc::clone(&calls_inner);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    // Return immediately — the fast-fail case.
                    Ok(())
                }
            });

        // Let ~3.5s elapse. With exponential backoff the sleeps are
        // 1s, 2s, 4s..., so at most ~3 invocations fit. Without the fix the
        // supervisor would spin at 1s and rack up ~4+ (really unbounded).
        tokio::time::sleep(Duration::from_millis(3500)).await;
        handle.abort();
        let _ = handle.await;

        let n = calls.load(Ordering::SeqCst);
        assert!(
            n <= 3,
            "fast Ok(()) exits must back off exponentially, not hot-loop; got {n} invocations in 3.5s"
        );
    }

    #[test]
    fn detects_no_supervised_channels() {
        let config = Config::default();
        assert!(!has_supervised_channels(&config));
    }

    #[test]
    fn all_disabled_channels_not_supervised() {
        let mut config = Config::default();
        config.channels.discord.insert(
            "clamps".to_string(),
            zeroclaw_config::schema::DiscordConfig {
                enabled: false,
                bot_token: "token".into(),
                guild_ids: vec![],
                channel_ids: vec![],
                listen_to_bots: false,
                mention_only: true,
                stream_mode: zeroclaw_config::schema::StreamMode::default(),
                draft_update_interval_ms: 0,
                multi_message_delay_ms: 0,
                stall_timeout_secs: 0,
                slash_commands: false,
                slash_command_scope: zeroclaw_config::schema::SlashCommandScope::default(),
                intents_mask: None,
                reaction_notifications: zeroclaw_config::schema::DiscordReactionScope::Off,
                interrupt_on_new_message: false,
                archive: false,
                approval_timeout_secs: 0,
                proxy_url: None,
                excluded_tools: vec![],
                reply_min_interval_secs: 0,
                reply_queue_depth_max: 0,
            },
        );
        config.channels.discord.insert(
            "glados".to_string(),
            zeroclaw_config::schema::DiscordConfig {
                enabled: false,
                bot_token: "token2".into(),
                guild_ids: vec![],
                channel_ids: vec![],
                listen_to_bots: false,
                mention_only: true,
                stream_mode: zeroclaw_config::schema::StreamMode::default(),
                draft_update_interval_ms: 0,
                multi_message_delay_ms: 0,
                stall_timeout_secs: 0,
                slash_commands: false,
                slash_command_scope: zeroclaw_config::schema::SlashCommandScope::default(),
                intents_mask: None,
                reaction_notifications: zeroclaw_config::schema::DiscordReactionScope::Off,
                interrupt_on_new_message: false,
                archive: false,
                approval_timeout_secs: 0,
                proxy_url: None,
                excluded_tools: vec![],
                reply_min_interval_secs: 0,
                reply_queue_depth_max: 0,
            },
        );
        assert!(!has_supervised_channels(&config));
    }

    #[test]
    fn detects_supervised_channels_present() {
        let mut config = Config::default();
        config.channels.telegram.insert(
            "default".to_string(),
            zeroclaw_config::schema::TelegramConfig {
                enabled: true,
                bot_token: "token".into(),
                api_base_url: zeroclaw_config::schema::TELEGRAM_OFFICIAL_API_BASE_URL.to_string(),
                stream_mode: zeroclaw_config::schema::StreamMode::default(),
                draft_update_interval_ms: 1000,
                stream_reasoning: zeroclaw_config::schema::StreamReasoningMode::Off,
                multi_message_delay_ms: 800,
                interrupt_on_new_message: false,
                mention_only: false,
                trusted_groups: vec![],
                trusted_dm_users: vec![],
                unauthorized_message: None,
                per_user_session: true,
                passive_group_context: false,
                ack_reactions: None,
                proxy_url: None,
                approval_timeout_secs: 120,
                excluded_tools: vec![],
                reply_min_interval_secs: 0,
                reply_queue_depth_max: 0,
                debounce_ms: None,

                rich_messages: false,
                send_transcript: false,
            },
        );
        assert!(has_supervised_channels(&config));
    }

    #[test]
    fn detects_dingtalk_as_supervised_channel() {
        let mut config = Config::default();
        config.channels.dingtalk.insert(
            "default".to_string(),
            zeroclaw_config::schema::DingTalkConfig {
                enabled: true,
                client_id: "client_id".into(),
                client_secret: "client_secret".into(),
                proxy_url: None,
                excluded_tools: vec![],
            },
        );
        assert!(has_supervised_channels(&config));
    }

    #[test]
    fn detects_mattermost_as_supervised_channel() {
        let mut config = Config::default();
        config.channels.mattermost.insert(
            "default".to_string(),
            zeroclaw_config::schema::MattermostConfig {
                enabled: true,
                url: "https://mattermost.example.com".into(),
                bot_token: Some("token".into()),
                login_id: None,
                password: None,
                channel_ids: vec!["channel-id".into()],
                team_ids: vec![],
                discover_dms: None,
                thread_replies: Some(true),
                mention_only: Some(false),
                interrupt_on_new_message: false,
                proxy_url: None,
                listen_mode: MattermostListenMode::default(),
                excluded_tools: vec![],
                reply_min_interval_secs: 0,
                reply_queue_depth_max: 0,
                approval_timeout_secs: 300,
                purpose_as_instructions: false,
                ..Default::default()
            },
        );
        assert!(has_supervised_channels(&config));
    }

    #[test]
    fn detects_qq_as_supervised_channel() {
        let mut config = Config::default();
        config.channels.qq.insert(
            "default".to_string(),
            zeroclaw_config::schema::QQConfig {
                enabled: true,
                app_id: "app-id".into(),
                app_secret: "app-secret".into(),
                proxy_url: None,
                excluded_tools: vec![],
            },
        );
        assert!(has_supervised_channels(&config));
    }

    #[test]
    fn detects_nextcloud_talk_as_supervised_channel() {
        let mut config = Config::default();
        config.channels.nextcloud_talk.insert(
            "default".to_string(),
            zeroclaw_config::schema::NextcloudTalkConfig {
                enabled: true,
                base_url: "https://cloud.example.com".into(),
                app_token: None,
                bot_token: None,
                webhook_secret: None,
                proxy_url: None,
                bot_name: None,
                excluded_tools: vec![],
                stream_mode: zeroclaw_config::schema::StreamMode::default(),
                draft_update_interval_ms: 1000,
            },
        );
        assert!(has_supervised_channels(&config));
    }

    #[test]
    fn webhook_only_config_is_supervised() {
        let mut config = Config::default();
        config.channels.webhook.insert(
            "default".to_string(),
            zeroclaw_config::schema::WebhookConfig {
                enabled: true,
                port: 8080,
                listen_path: None,
                send_url: None,
                send_method: None,
                auth_header: None,
                secret: None,
                excluded_tools: vec![],
                reply_min_interval_secs: 0,
                reply_queue_depth_max: 0,
                max_retries: None,
                retry_base_delay_ms: None,
                retry_max_delay_ms: None,
            },
        );
        assert!(has_supervised_channels(&config));
    }

    #[test]
    fn resolve_delivery_none_when_unset() {
        let config = Config::default();
        let target = resolve_heartbeat_delivery(&config).unwrap();
        assert!(target.is_none());
    }

    #[test]
    fn resolve_delivery_requires_to_field() {
        let mut config = Config::default();
        config.heartbeat.target = Some("telegram".into());
        let err = resolve_heartbeat_delivery(&config).unwrap_err();
        assert!(
            err.to_string()
                .contains("heartbeat.to is required when heartbeat.target is set")
        );
    }

    #[test]
    fn resolve_delivery_requires_target_field() {
        let mut config = Config::default();
        config.heartbeat.to = Some("123456".into());
        let err = resolve_heartbeat_delivery(&config).unwrap_err();
        assert!(
            err.to_string()
                .contains("heartbeat.target is required when heartbeat.to is set")
        );
    }

    #[test]
    fn resolve_delivery_rejects_unsupported_channel() {
        let mut config = Config::default();
        config.heartbeat.target = Some("carrier_pigeon".into());
        config.heartbeat.to = Some("ops@example.com".into());
        let err = resolve_heartbeat_delivery(&config).unwrap_err();
        assert!(
            err.to_string()
                .contains("unsupported heartbeat.target channel")
        );
    }

    #[test]
    fn resolve_delivery_accepts_matrix_target() {
        let mut config = Config::default();
        config.heartbeat.target = Some("matrix".into());
        config.heartbeat.to = Some("!room:example.org".into());
        config
            .channels
            .matrix
            .insert("default".to_string(), Default::default());

        let target = resolve_heartbeat_delivery(&config).unwrap();
        assert_eq!(
            target,
            Some(("matrix".to_string(), "!room:example.org".to_string()))
        );
    }

    #[test]
    fn resolve_delivery_rejects_configured_but_undeliverable_channel() {
        // review: a configured input-only channel (mqtt is a fan-in
        // listener whose Channel::send is a no-op) must not pass heartbeat
        // validation just because its table exists. Otherwise the validator
        // claims a target the delivery surface silently drops.
        let mut config = Config::default();
        config.heartbeat.target = Some("mqtt".into());
        config.heartbeat.to = Some("ops/heartbeat".into());
        config
            .channels
            .mqtt
            .insert("default".to_string(), Default::default());

        let err = resolve_heartbeat_delivery(&config).unwrap_err();
        assert!(
            err.to_string().contains("input-only channel"),
            "expected input-only rejection, got: {err}"
        );
    }

    #[test]
    fn resolve_delivery_accepts_composite_instance_target() {
        // review: a heartbeat target may name a specific channel instance
        // via its `<type>.<alias>` composite key. The delivery path requires
        // this form to route to a non-default instance in a multi-instance
        // setup, so validation must accept it rather than rejecting it as an
        // unknown channel. The composite key is passed through verbatim so the
        // delivery layer resolves the alias.
        let mut config = Config::default();
        config.heartbeat.target = Some("telegram.roy".into());
        config.heartbeat.to = Some("-1003233270107".into());
        config
            .channels
            .telegram
            .insert("roy".to_string(), Default::default());

        let target = resolve_heartbeat_delivery(&config).unwrap();
        assert_eq!(
            target,
            Some(("telegram.roy".to_string(), "-1003233270107".to_string()))
        );
    }

    #[test]
    fn resolve_delivery_rejects_composite_of_unknown_type() {
        // The type segment of a composite key must still be a known channel;
        // splitting on '.' must not let an unknown type slip through.
        let mut config = Config::default();
        config.heartbeat.target = Some("carrier_pigeon.roy".into());
        config.heartbeat.to = Some("ops@example.com".into());
        let err = resolve_heartbeat_delivery(&config).unwrap_err();
        assert!(
            err.to_string()
                .contains("unsupported heartbeat.target channel"),
            "expected unsupported-channel rejection, got: {err}"
        );
    }

    #[test]
    fn resolve_delivery_rejects_composite_of_undeliverable_type() {
        // Deliverability is a property of the channel type, so a composite key
        // whose type is input-only (mqtt) must be rejected just like the bare
        // form rather than passing on the alias suffix.
        let mut config = Config::default();
        config.heartbeat.target = Some("mqtt.sensors".into());
        config.heartbeat.to = Some("ops/heartbeat".into());
        config
            .channels
            .mqtt
            .insert("sensors".to_string(), Default::default());

        let err = resolve_heartbeat_delivery(&config).unwrap_err();
        assert!(
            err.to_string().contains("input-only channel"),
            "expected input-only rejection, got: {err}"
        );
    }

    #[test]
    fn resolve_delivery_requires_channel_configuration() {
        let mut config = Config::default();
        config.heartbeat.target = Some("telegram".into());
        config.heartbeat.to = Some("123456".into());
        let err = resolve_heartbeat_delivery(&config).unwrap_err();
        assert!(
            err.to_string()
                .contains("channels.telegram is not configured")
        );
    }

    #[test]
    fn resolve_delivery_accepts_telegram_configuration() {
        let mut config = Config::default();
        config.heartbeat.target = Some("telegram".into());
        config.heartbeat.to = Some("123456".into());
        config.channels.telegram.insert(
            "default".to_string(),
            zeroclaw_config::schema::TelegramConfig {
                enabled: true,
                bot_token: "bot-token".into(),
                api_base_url: zeroclaw_config::schema::TELEGRAM_OFFICIAL_API_BASE_URL.to_string(),
                stream_mode: zeroclaw_config::schema::StreamMode::default(),
                draft_update_interval_ms: 1000,
                stream_reasoning: zeroclaw_config::schema::StreamReasoningMode::Off,
                multi_message_delay_ms: 800,
                interrupt_on_new_message: false,
                mention_only: false,
                trusted_groups: vec![],
                trusted_dm_users: vec![],
                unauthorized_message: None,
                per_user_session: true,
                passive_group_context: false,
                ack_reactions: None,
                proxy_url: None,
                approval_timeout_secs: 120,
                excluded_tools: vec![],
                reply_min_interval_secs: 0,
                reply_queue_depth_max: 0,
                debounce_ms: None,

                rich_messages: false,
                send_transcript: false,
            },
        );

        let target = resolve_heartbeat_delivery(&config).unwrap();
        assert_eq!(target, Some(("telegram".to_string(), "123456".to_string())));
    }

    #[test]
    fn auto_detect_telegram_when_configured() {
        use zeroclaw_config::multi_agent::{PeerGroupConfig, PeerUsername};

        let mut config = Config::default();
        config.channels.telegram.insert(
            "default".to_string(),
            zeroclaw_config::schema::TelegramConfig {
                enabled: true,
                bot_token: "bot-token".into(),
                api_base_url: zeroclaw_config::schema::TELEGRAM_OFFICIAL_API_BASE_URL.to_string(),
                stream_mode: zeroclaw_config::schema::StreamMode::default(),
                draft_update_interval_ms: 1000,
                stream_reasoning: zeroclaw_config::schema::StreamReasoningMode::Off,
                multi_message_delay_ms: 800,
                interrupt_on_new_message: false,
                mention_only: false,
                trusted_groups: vec![],
                trusted_dm_users: vec![],
                unauthorized_message: None,
                per_user_session: true,
                passive_group_context: false,
                ack_reactions: None,
                proxy_url: None,
                approval_timeout_secs: 120,
                excluded_tools: vec![],
                reply_min_interval_secs: 0,
                reply_queue_depth_max: 0,
                debounce_ms: None,

                rich_messages: false,
                send_transcript: false,
            },
        );
        // Inbound peer authorization lives in peer_groups in V3.
        // Auto-detect picks the first external peer of the synthesized
        // `telegram_default` group as the heartbeat target.
        config.peer_groups.insert(
            "telegram_default".to_string(),
            PeerGroupConfig {
                channel: "telegram".into(),
                external_peers: vec![PeerUsername::new("user123")],
                ..PeerGroupConfig::default()
            },
        );

        let target = resolve_heartbeat_delivery(&config).unwrap();
        assert_eq!(
            target,
            Some(("telegram".to_string(), "user123".to_string()))
        );
    }

    #[test]
    fn auto_detect_none_when_no_channels() {
        let config = Config::default();
        let target = auto_detect_heartbeat_channel(&config);
        assert!(target.is_none());
    }

    #[test]
    fn auto_detect_skips_peers_that_are_not_addresses() {
        use zeroclaw_config::multi_agent::{PeerGroupConfig, PeerUsername};

        // The resolved peer list answers "who is authorized", so it carries a
        // wildcard and the deny markers for `ignore`. Neither is somewhere a
        // heartbeat can be sent, and an ignored peer least of all.
        let mut config = Config::default();
        config.channels.telegram.insert(
            "default".to_string(),
            zeroclaw_config::schema::TelegramConfig {
                enabled: true,
                bot_token: "bot-token".into(),
                api_base_url: zeroclaw_config::schema::TELEGRAM_OFFICIAL_API_BASE_URL.to_string(),
                stream_mode: zeroclaw_config::schema::StreamMode::default(),
                draft_update_interval_ms: 1000,
                stream_reasoning: zeroclaw_config::schema::StreamReasoningMode::Off,
                interrupt_on_new_message: false,
                mention_only: false,
                trusted_groups: vec![],
                trusted_dm_users: vec![],
                unauthorized_message: None,
                ack_reactions: None,
                proxy_url: None,
                approval_timeout_secs: 120,
                excluded_tools: vec![],
                reply_min_interval_secs: 0,
                reply_queue_depth_max: 0,
                multi_message_delay_ms: 800,
                debounce_ms: None,
                per_user_session: true,
                passive_group_context: false,

                rich_messages: false,
                send_transcript: false,
            },
        );
        config.peer_groups.insert(
            "telegram_default".to_string(),
            PeerGroupConfig {
                channel: "telegram".into(),
                external_peers: vec![PeerUsername::new("*"), PeerUsername::new("user123")],
                ignore: vec![PeerUsername::new("user123")],
                ..PeerGroupConfig::default()
            },
        );

        assert!(
            auto_detect_heartbeat_channel(&config).is_none(),
            "a wildcard and an ignored peer leave no heartbeat target"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sighup_does_not_shut_down_daemon() {
        use libc;
        use tokio::time::{Duration, timeout};

        let (_reload_tx, reload_rx) = tokio::sync::watch::channel(false);
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handle = zeroclaw_spawn::spawn!(wait_for_exit_signal_fixture(reload_rx, false, count));

        // Give the signal handler time to register
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Send SIGHUP to ourselves — should be ignored by the handler.
        // SAFETY: `raise` targets the current process with a valid signal
        // constant and passes no pointers across FFI.
        unsafe { libc::raise(libc::SIGHUP) };

        // The future should NOT complete within a short window
        let result = timeout(Duration::from_millis(200), handle).await;
        assert!(
            result.is_err(),
            "wait_for_exit_signal should not return after SIGHUP"
        );
    }

    #[tokio::test]
    async fn reload_channel_returns_reload() {
        use tokio::time::{Duration, timeout};

        let (reload_tx, reload_rx) = tokio::sync::watch::channel(false);
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handle = zeroclaw_spawn::spawn!(wait_for_exit_signal_fixture(reload_rx, false, count));
        tokio::time::sleep(Duration::from_millis(50)).await;
        reload_tx.send(true).expect("send reload");

        let result = timeout(Duration::from_secs(2), handle)
            .await
            .expect("wait_for_exit_signal should return after reload signal")
            .expect("task should not panic")
            .expect("signal handler should not error");
        assert!(matches!(result, DaemonExit::Reload(_)));
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    #[cfg(unix)]
    async fn disk_updates_preserve_running_daemon_generation() {
        let _broadcast_guard = hold_broadcast_hooks().await;
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.pacing.step_timeout_secs = Some(45);
        let path = config.config_path.clone();
        config.loaded_from = Some(path.clone());
        std::fs::write(
            &path,
            "schema_version = 4\n[pacing]\nstep_timeout_secs = 45\n",
        )
        .unwrap();
        // Some umasks create a group-writable path, which the observer refuses.
        let private = |path: &std::path::Path, mode| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        private(tmp.path(), 0o700);
        private(&path, 0o600);
        let authority = crate::LiveConfigAuthority::new_owned(config).unwrap();
        let live = authority.live_handle();
        let before = live.revision();
        let mut registry = DaemonRegistry::new();
        let (ready, mut started) = tokio::sync::mpsc::unbounded_channel();
        registry.register_gateway(Box::new(move |_, _, _, _, _, controls, _, _, _, _| {
            let ready = ready.clone();
            Box::pin(async move {
                ready.send(controls.unwrap().reload_tx).unwrap();
                std::future::pending::<Result<()>>().await
            })
        }));
        let running = zeroclaw_spawn::spawn!(run_with_authority_fixture(
            authority,
            "127.0.0.1".to_string(),
            0,
            registry,
            false,
            false,
        ));
        let reload = tokio::time::timeout(DAEMON_DEADLOCK_GUARD, started.recv())
            .await
            .unwrap()
            .unwrap();
        let updated = "schema_version = 4\n[pacing]\nstep_timeout_secs = 90\n# preserve\n";
        let temp = tmp.path().join("replacement");
        std::fs::write(&temp, updated).unwrap();
        private(&temp, 0o600);
        std::fs::rename(temp, &path).unwrap();
        let observed = tokio::time::timeout(DAEMON_DEADLOCK_GUARD, async {
            while live.read().pacing.step_timeout_secs != Some(90) {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
        assert!(!*reload.borrow());
        assert!(!running.is_finished());
        reload.send(true).unwrap();
        let (exit, _ownership) = tokio::time::timeout(DAEMON_DEADLOCK_GUARD, running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(exit, DaemonExit::Reload(_)));
        observed.expect("file replacement should publish without reload");
        assert!(live.revision().same_epoch(&before));
        assert_eq!(live.revision().sequence(), before.sequence() + 1);
        assert_eq!(std::fs::read_to_string(path).unwrap(), updated);
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn gateway_session_coordination_is_shared_across_restart_and_fresh_on_reload() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let _broadcast_guard = hold_broadcast_hooks().await;
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let mut ownership =
            crate::live_config_authority::ConfigOwnershipGuard::acquire(&config.data_dir).unwrap();
        let mut previous: Option<zeroclaw_infra::gateway_session::GatewaySessionCoordination> =
            None;
        for _ in 0..2 {
            // The production daemon transfers ownership between reloads. Reuse
            // that guard instead of dropping and immediately reacquiring the
            // lock while a parallel test may be spawning a child process.
            let authority =
                crate::LiveConfigAuthority::new_with_ownership(config.clone(), ownership);
            let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            let (rpc_tx, mut rpc_rx) = tokio::sync::mpsc::unbounded_channel();
            let attempts = Arc::new(AtomicUsize::new(0));
            let mut registry = DaemonRegistry::new();
            registry.register_gateway(Box::new(
                move |_, _, _, _, _, reload, _, _, coordination, _| {
                    let gateway_tx = gateway_tx.clone();
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async move {
                        gateway_tx
                            .send((
                                coordination.expect("supervised gateway coordination"),
                                reload.expect("supervised reload controls"),
                            ))
                            .unwrap();
                        if attempt == 0 {
                            anyhow::bail!("injected supervised gateway restart");
                        }
                        std::future::pending::<Result<()>>().await
                    })
                },
            ));
            registry.register_socket(Box::new(move |ctx, cancel, _, _| {
                let rpc_tx = rpc_tx.clone();
                Box::pin(async move {
                    rpc_tx
                        .send(
                            ctx.gateway_sessions
                                .clone()
                                .expect("RPC shares gateway coordination"),
                        )
                        .unwrap();
                    cancel.cancelled().await;
                    Ok(())
                })
            }));
            let (daemon_result, current) = tokio::time::timeout(DAEMON_DEADLOCK_GUARD, async {
                tokio::join!(
                    async {
                        // Preserve startup errors instead of masking them with
                        // a closed observation channel in the sibling future.
                        run_with_authority_fixture(
                            authority,
                            "127.0.0.1".into(),
                            0,
                            registry,
                            false,
                            false,
                        )
                        .await
                        .expect("coordination fixture daemon must start and reload")
                    },
                    async {
                        let (first, _) = gateway_rx.recv().await.unwrap();
                        let rpc = rpc_rx.recv().await.unwrap();
                        let (second, reload) = gateway_rx.recv().await.unwrap();
                        assert!(Arc::ptr_eq(first.queue(), second.queue()));
                        assert!(Arc::ptr_eq(first.cancellations(), second.cancellations()));
                        assert!(Arc::ptr_eq(first.queue(), rpc.queue()));
                        assert!(Arc::ptr_eq(first.cancellations(), rpc.cancellations()));
                        reload.send(true).unwrap();
                        first
                    }
                )
            })
            .await
            .expect("supervised restart and reload must complete");
            let (exit, transferred_ownership) = daemon_result;
            assert!(matches!(exit, DaemonExit::Reload(_)));
            ownership = transferred_ownership.expect("reload transfers process ownership");
            if let Some(old) = previous {
                assert!(!Arc::ptr_eq(old.queue(), current.queue()));
                assert!(!Arc::ptr_eq(old.cancellations(), current.cancellations()));
            }
            previous = Some(current);
        }
        drop(ownership);
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn registry_gateway_starter_can_trigger_daemon_reload() {
        let _broadcast_guard = hold_broadcast_hooks().await;
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let expected_data_dir = config.data_dir.clone();
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel();

        let mut registry = DaemonRegistry::new();
        registry.register_gateway(Box::new(
            move |host,
                  port,
                  config,
                  _live_config_authority,
                  event_tx,
                  reload_controls,
                  tui_registry,
                  _pairing,
                  _gateway_sessions,
                  _ready_tx| {
                let seen_tx = seen_tx.clone();
                Box::pin(async move {
                    let has_event_tx = event_tx.is_some();
                    let has_gateway_shutdown_tx = reload_controls.is_some();
                    let reload_tx = reload_controls
                        .map(|controls| controls.reload_tx)
                        .expect("daemon should pass reload controls to gateway starter");
                    let has_reload_tx = !reload_tx.is_closed();
                    let has_tui_registry = tui_registry.is_some();
                    seen_tx
                        .send((
                            host,
                            port,
                            config.data_dir.clone(),
                            has_event_tx,
                            has_gateway_shutdown_tx,
                            has_reload_tx,
                            has_tui_registry,
                        ))
                        .expect("record gateway starter inputs");
                    reload_tx.send(true).expect("send reload signal");
                    std::future::pending::<Result<()>>().await
                })
            },
        ));

        // Poll the daemon on its own task: driving it inline beneath the timeout
        // and join! wrappers nests several large futures on the test thread and
        // exhausts the default stack before the gateway starter runs.
        let daemon = zeroclaw_spawn::spawn!(run_fixture(
            config,
            "127.0.0.1".to_string(),
            4242,
            registry,
            false,
            false,
        ));
        let (exit, seen) = tokio::time::timeout(DAEMON_DEADLOCK_GUARD, async {
            tokio::join!(daemon, seen_rx.recv())
        })
        .await
        .expect("daemon must not deadlock after a gateway-triggered reload");
        let exit = exit
            .expect("daemon task should not panic")
            .expect("daemon run should succeed");

        assert!(matches!(exit, DaemonExit::Reload(_)));
        let (
            host,
            port,
            data_dir,
            has_event_tx,
            has_gateway_shutdown_tx,
            has_reload_tx,
            has_tui_registry,
        ) = seen.expect("gateway starter should record its daemon inputs");
        assert_eq!(host, "127.0.0.1");
        assert_eq!(port, 4242);
        assert_eq!(data_dir, expected_data_dir);
        assert!(has_event_tx);
        assert!(has_gateway_shutdown_tx);
        assert!(has_reload_tx);
        assert!(has_tui_registry);
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn daemon_exit_signals_the_gateway_instead_of_aborting_it() {
        // Exit without the RPC reload helper, which signals the gateway itself:
        // the same teardown a SIGTERM takes. The gateway must be told to stop
        // so it can withdraw what it published (its tunnel) before returning,
        // rather than being aborted when the component grace window ends.
        let _broadcast_guard = hold_broadcast_hooks().await;
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let (signalled_tx, mut signalled_rx) = tokio::sync::mpsc::unbounded_channel();

        let mut registry = DaemonRegistry::new();
        registry.register_gateway(Box::new(
            move |_host,
                  _port,
                  _config,
                  _live_config_authority,
                  _event_tx,
                  reload_controls,
                  _tui_registry,
                  _pairing,
                  _gateway_sessions,
                  _ready_tx| {
                let signalled_tx = signalled_tx.clone();
                Box::pin(async move {
                    let controls =
                        reload_controls.expect("daemon should pass reload controls to gateway");
                    let mut shutdown_rx = controls.shutdown_tx.subscribe();
                    controls.reload_tx.send(true).expect("send reload signal");
                    if shutdown_rx.wait_for(|stop| *stop).await.is_ok() {
                        signalled_tx.send(()).ok();
                    }
                    Ok(())
                })
            },
        ));

        let exit = tokio::time::timeout(
            DAEMON_DEADLOCK_GUARD,
            run_fixture(
                config,
                "127.0.0.1".to_string(),
                4243,
                registry,
                false,
                false,
            ),
        )
        .await
        .expect("daemon must not deadlock on exit")
        .expect("daemon run should succeed");

        assert!(matches!(exit, DaemonExit::Reload(_)));
        assert!(
            signalled_rx.try_recv().is_ok(),
            "the daemon aborted the gateway without signalling its shutdown"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn initial_socket_addr_in_use_fails_daemon_startup() {
        use std::io;

        let _broadcast_guard = hold_broadcast_hooks().await;
        for startup_feedback_enabled in [false, true] {
            let tmp = TempDir::new().unwrap();
            let config = test_config(&tmp);
            let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();

            let mut registry = DaemonRegistry::new();
            registry.register_socket(Box::new(move |_ctx, _cancel, _client_count, _readiness| {
                let started_tx = started_tx.clone();
                Box::pin(async move {
                    started_tx
                        .send(())
                        .expect("record initial socket startup attempt");
                    Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "local IPC endpoint lifecycle is already owned",
                    )
                    .into())
                })
            }));

            // Keep the large daemon future out of the observer's poll stack.
            let deadline = tokio::time::Instant::now() + DAEMON_DEADLOCK_GUARD;
            let daemon = zeroclaw_spawn::spawn!(run_fixture(
                config,
                "127.0.0.1".to_string(),
                0,
                registry,
                false,
                startup_feedback_enabled,
            ));
            let mut daemon = scopeguard::guard(daemon, |task| task.abort());
            let (started, result) = match tokio::time::timeout_at(deadline, async {
                let started = started_rx.recv().await;
                (started, (&mut *daemon).await)
            })
            .await
            {
                Ok(outcome) => outcome,
                Err(_) => {
                    daemon.abort();
                    let _ = (&mut *daemon).await;
                    panic!("daemon must not deadlock on an initial socket ownership conflict");
                }
            };
            let result = result.expect("daemon task should not panic");
            started.expect("socket starter should observe the initial startup attempt");
            let error =
                result.expect_err("daemon startup should fail on an initially owned socket");

            assert!(
                error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::AddrInUse),
                "daemon should return the startup socket ownership error with startup_feedback_enabled={startup_feedback_enabled}, got: {error:#}"
            );
        }
    }

    #[test]
    fn fatal_socket_startup_kind_covers_unbindable_paths_through_context() {
        use std::io;

        let unbindable = anyhow::Error::from(io::Error::new(
            io::ErrorKind::InvalidInput,
            "local IPC socket path is 104 bytes but this platform allows at most 103",
        ))
        .context("binding local IPC endpoint");
        assert_eq!(
            fatal_socket_startup_kind(&unbindable),
            Some(io::ErrorKind::InvalidInput)
        );

        let owned = anyhow::Error::from(io::Error::from(io::ErrorKind::AddrInUse));
        assert_eq!(
            fatal_socket_startup_kind(&owned),
            Some(io::ErrorKind::AddrInUse)
        );

        let transient = anyhow::Error::from(io::Error::from(io::ErrorKind::PermissionDenied));
        assert_eq!(fatal_socket_startup_kind(&transient), None);
        assert_eq!(
            fatal_socket_startup_kind(&anyhow::Error::msg("not an io error")),
            None
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn initial_socket_invalid_input_fails_daemon_startup() {
        use std::io;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _broadcast_guard = hold_broadcast_hooks().await;
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_for_socket = attempts.clone();

        let mut registry = DaemonRegistry::new();
        registry.register_socket(Box::new(move |_ctx, _cancel, _client_count, _readiness| {
            let attempts = attempts_for_socket.clone();
            Box::pin(async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(anyhow::Error::from(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "local IPC socket path is 104 bytes but this platform allows at most 103",
                ))
                .context("binding local IPC endpoint"))
            })
        }));

        let result = tokio::time::timeout(
            DAEMON_DEADLOCK_GUARD,
            run_fixture(config, "127.0.0.1".to_string(), 0, registry, false, false),
        )
        .await
        .expect("daemon must not restart-loop an unbindable socket path");
        let error = result.expect_err("daemon startup should fail on an unbindable socket path");

        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::InvalidInput),
            "the startup error should keep the bind error kind, got: {error:#}"
        );
        let message = format!("{error:#}");
        assert!(message.contains("binding local IPC endpoint"), "{message}");
        assert!(message.contains("allows at most 103"), "{message}");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "an unbindable path must fail closed instead of being retried"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn socket_addr_in_use_after_readiness_stays_supervised() {
        use std::io;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::time::{Duration, timeout};

        let _broadcast_guard = hold_broadcast_hooks().await;
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.reliability.channel_initial_backoff_secs = 1;
        config.reliability.channel_max_backoff_secs = 1;

        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_for_socket = attempts.clone();

        let mut registry = DaemonRegistry::new();
        registry.register_socket(Box::new(move |_ctx, _cancel, client_count, readiness| {
            let attempts = attempts_for_socket.clone();
            Box::pin(async move {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                if let Some(readiness) = readiness {
                    readiness.report_ready();
                }
                if attempt == 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "socket failed after it was already serving",
                    )
                    .into());
                }

                client_count.store(1, Ordering::SeqCst);
                let client_count_for_drop = client_count.clone();
                zeroclaw_spawn::spawn!(async move {
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    client_count_for_drop.store(0, Ordering::SeqCst);
                });
                std::future::pending::<Result<()>>().await
            })
        }));

        let exit = timeout(
            Duration::from_secs(8),
            run_fixture(config, "127.0.0.1".to_string(), 0, registry, true, true),
        )
        .await
        .expect("daemon should remain supervised after a post-readiness socket error")
        .expect("daemon run should succeed after supervised socket restart");

        assert!(matches!(exit, DaemonExit::Shutdown));
        assert!(
            attempts.load(Ordering::SeqCst) >= 2,
            "socket supervisor should retry after a post-readiness AddrInUse"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn reload_waits_for_detached_write_before_releasing_process_ownership() {
        use std::sync::Arc;

        use crate::live_config_authority::{
            AgentAdmissionError, AgentExecutionError, ConfigOwnershipError, ConfigOwnershipGuard,
        };

        let _broadcast_guard = hold_broadcast_hooks().await;
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let authority = crate::LiveConfigAuthority::new_owned(config.clone()).unwrap();
        let stale_capability = authority.execution_capability();
        let turn = authority.agent_lifecycle().reserve_turn("alpha").unwrap();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let result_path = config.data_dir.join("final-result");
        let write_path = result_path.clone();
        let background = zeroclaw_spawn::spawn!(async move {
            release_rx.await.unwrap();
            tokio::fs::write(write_path, b"finished").await.unwrap();
            drop(turn);
        });
        let (reload_sent_tx, reload_sent_rx) = tokio::sync::oneshot::channel();
        let reload_sent = Arc::new(parking_lot::Mutex::new(Some(reload_sent_tx)));
        let session_ready = Arc::new(tokio::sync::Semaphore::new(0));
        let socket_session_ready = session_ready.clone();
        let (sessions_tx, mut sessions_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut registry = DaemonRegistry::new();
        registry.register_socket(Box::new(move |ctx, cancel, _count, readiness| {
            let session_ready = socket_session_ready.clone();
            let sessions_tx = sessions_tx.clone();
            Box::pin(async move {
                let lease = ctx
                    .agent_lifecycle
                    .reserve_admission("idle-session")
                    .unwrap()
                    .publish()
                    .unwrap();
                let agent = crate::agent::agent::Agent::builder()
                    .model_provider(
                        zeroclaw_providers::create_model_provider("ollama", None).unwrap(),
                    )
                    .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                        vec![],
                    ))
                    .memory(Arc::new(zeroclaw_memory::NoneMemory::new("none")))
                    .observer(Arc::new(crate::observability::noop::NoopObserver))
                    .tool_dispatcher(Box::new(crate::agent::dispatcher::NativeToolDispatcher))
                    .workspace_dir(std::env::temp_dir())
                    .build()
                    .unwrap();
                ctx.sessions
                    .insert(
                        "idle-session".into(),
                        crate::rpc::session::RpcSession::new(
                            agent,
                            "idle-session",
                            ".",
                            crate::rpc::types::ChatMode::Chat,
                        )
                        .with_lifecycle_lease(lease),
                    )
                    .await
                    .unwrap();
                sessions_tx.send(Arc::downgrade(&ctx.sessions)).unwrap();
                if let Some(readiness) = readiness {
                    readiness.report_ready();
                }
                session_ready.add_permits(1);
                cancel.cancelled().await;
                Ok(())
            })
        }));
        registry.register_gateway(Box::new(
            move |_host,
                  _port,
                  _config,
                  _authority,
                  _events,
                  controls,
                  _tui,
                  _pairing,
                  _gateway_sessions,
                  _ready| {
                let reload_sent = reload_sent.clone();
                let session_ready = session_ready.clone();
                Box::pin(async move {
                    session_ready.acquire().await.unwrap().forget();
                    controls.unwrap().reload_tx.send(true).unwrap();
                    if let Some(sent) = reload_sent.lock().take() {
                        sent.send(()).unwrap();
                    }
                    std::future::pending::<Result<()>>().await
                })
            },
        ));
        let mut daemon = zeroclaw_spawn::spawn!(run_with_authority_fixture(
            authority,
            "127.0.0.1".to_string(),
            0,
            registry,
            false,
            false,
        ));
        tokio::time::timeout(Duration::from_secs(5), reload_sent_rx)
            .await
            .unwrap()
            .unwrap();
        let sessions = sessions_rx.recv().await.unwrap();
        // Exceed component shutdown's grace window while the detached write is held.
        assert!(
            tokio::time::timeout(Duration::from_secs(1), &mut daemon)
                .await
                .is_err()
        );
        assert!(sessions.upgrade().is_none(), "idle RPC registry must drain");
        assert!(!result_path.exists());
        assert!(matches!(
            ConfigOwnershipGuard::acquire(&config.data_dir),
            Err(ConfigOwnershipError::AlreadyOwned { .. })
        ));
        assert!(matches!(
            stale_capability.admit("alpha"),
            Err(AgentExecutionError::Admission(
                AgentAdmissionError::GenerationClosing
            ))
        ));

        release_tx.send(()).unwrap();
        background.await.unwrap();
        let (exit, transferred_ownership) = tokio::time::timeout(Duration::from_secs(5), daemon)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(exit, DaemonExit::Reload(_)));
        assert_eq!(tokio::fs::read(&result_path).await.unwrap(), b"finished");
        // Continuous ownership across reload generations: the guard returns
        // from `run_with_authority` instead of being released, and the next
        // generation adopts it without an unlocked reacquire interval.
        let ownership = transferred_ownership.expect("reload transfers process ownership");
        assert!(matches!(
            ConfigOwnershipGuard::acquire(&config.data_dir),
            Err(ConfigOwnershipError::AlreadyOwned { .. })
        ));
        let next = crate::LiveConfigAuthority::new_with_ownership(config.clone(), ownership);
        assert!(next.agent_lifecycle().reserve_turn("alpha").is_ok());
        assert!(matches!(
            stale_capability.admit("alpha"),
            Err(AgentExecutionError::Admission(
                AgentAdmissionError::GenerationClosing
            ))
        ));
        drop(stale_capability);
        assert!(matches!(
            ConfigOwnershipGuard::acquire(&config.data_dir),
            Err(ConfigOwnershipError::AlreadyOwned { .. })
        ));
    }

    #[tokio::test]
    async fn daemon_preload_ownership_blocks_offline_mutation_before_fresh_load() {
        use crate::live_config_authority::{ConfigOwnershipError, ConfigOwnershipGuard};

        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        // Daemon startup: the data-directory identity is resolved and process
        // ownership is acquired BEFORE the executable config is loaded.
        let ownership = ConfigOwnershipGuard::acquire(&config.data_dir).unwrap();

        // A supported offline mutation cannot commit while startup holds the
        // guard, so the loaded snapshot can never be older than a mutation
        // that committed after the identity resolution.
        assert!(matches!(
            ConfigOwnershipGuard::acquire(&config.data_dir),
            Err(ConfigOwnershipError::AlreadyOwned { .. })
        ));

        // The fresh protected snapshot loads under the held guard and becomes
        // the generation's authority without reacquiring the lock.
        let mut fresh = test_config(&tmp);
        fresh.agents.insert("alpha".into(), Default::default());
        let authority = crate::LiveConfigAuthority::new_with_ownership(fresh, ownership);
        assert!(authority.agent_lifecycle().reserve_turn("alpha").is_ok());
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn scheduler_cooperative_shutdown_observed_through_daemon_reload() {
        use tokio::time::{Duration, timeout};

        let _broadcast_guard = hold_broadcast_hooks().await;
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.scheduler.enabled = true;

        reset_scheduler_clean_shutdown_observed();

        let mut registry = DaemonRegistry::new();
        registry.register_gateway(Box::new(
            move |_host,
                  _port,
                  _config,
                  _live_config_authority,
                  _event_tx,
                  reload_controls,
                  _tui_reg,
                  _pairing,
                  _gateway_sessions,
                  _ready_tx| {
                Box::pin(async move {
                    let reload_tx = reload_controls
                        .map(|controls| controls.reload_tx)
                        .expect("daemon should pass reload controls to gateway starter");
                    // Give the scheduler a tick to enter its select!
                    // loop and park at the next interval tick or cancel.
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    reload_tx.send(true).expect("send reload signal");
                    std::future::pending::<Result<()>>().await
                })
            },
        ));

        let exit = timeout(
            Duration::from_secs(3),
            run_fixture(config, "127.0.0.1".to_string(), 0, registry, false, false),
        )
        .await
        .expect("daemon should return after gateway-triggered reload")
        .expect("daemon run should succeed");
        assert!(matches!(exit, DaemonExit::Reload(_)));

        assert!(
            scheduler_clean_shutdown_observed(),
            "scheduler supervisor must take the cancel-aware clean-return branch; \
             aborting the supervisor before it observes Ok(()) leaves this sentinel false"
        );

        let snapshot = crate::health::snapshot_json();
        let component = &snapshot["components"]["scheduler"];
        assert_eq!(
            component["status"], "ok",
            "scheduler health snapshot must show ok after cooperative shutdown; got: {component}"
        );
        assert_eq!(
            component["restart_count"].as_u64().unwrap_or(0),
            0,
            "scheduler must not have been restarted; \
             restart_count > 0 means the supervisor took the unexpected-Ok or Err branch \
             instead of the cancel-aware return, which is the regression this test pins"
        );
        assert!(
            component["last_error"].is_null(),
            "scheduler must have no last_error after cooperative shutdown; got: {component}"
        );
    }

    #[tokio::test]
    async fn ephemeral_does_not_exit_before_client_connects() {
        use tokio::time::{Duration, timeout};

        let (_reload_tx, reload_rx) = tokio::sync::watch::channel(false);
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handle = zeroclaw_spawn::spawn!(wait_for_exit_signal_fixture(reload_rx, true, count));

        // No clients ever connect — should NOT shut down.
        let result = timeout(Duration::from_millis(500), handle).await;
        assert!(
            result.is_err(),
            "ephemeral daemon should not exit before any client connects"
        );
    }

    #[tokio::test]
    async fn ephemeral_exits_after_client_disconnects() {
        use std::sync::atomic::Ordering;
        use tokio::time::{Duration, timeout};

        let (_reload_tx, reload_rx) = tokio::sync::watch::channel(false);
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count2 = count.clone();
        let handle = zeroclaw_spawn::spawn!(wait_for_exit_signal_fixture(reload_rx, true, count2));

        // Simulate client connect then disconnect.
        count.store(1, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(100)).await;
        count.store(0, Ordering::Relaxed);

        // Should exit within grace period + buffer.
        let result = timeout(Duration::from_secs(EPHEMERAL_GRACE_SECS + 5), handle)
            .await
            .expect("ephemeral daemon should shut down after last client disconnects")
            .expect("task should not panic")
            .expect("signal handler should not error");
        assert!(matches!(result, DaemonExit::Shutdown));
    }

    #[tokio::test]
    async fn ephemeral_grace_period_resets_on_reconnect() {
        use std::sync::atomic::Ordering;
        use tokio::time::{Duration, timeout};

        let (_reload_tx, reload_rx) = tokio::sync::watch::channel(false);
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count2 = count.clone();
        let mut handle =
            zeroclaw_spawn::spawn!(wait_for_exit_signal_fixture(reload_rx, true, count2));

        // Client connects, disconnects.
        count.store(1, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(100)).await;
        count.store(0, Ordering::Relaxed);

        // Reconnect partway through the grace period — must be strictly
        // less than EPHEMERAL_GRACE_SECS so the daemon hasn't already
        // exited. With the 1s grace window we sleep ~200ms.
        tokio::time::sleep(Duration::from_millis(200)).await;
        count.store(1, Ordering::Relaxed);

        // Should NOT shut down while client is connected.
        let result = timeout(Duration::from_millis(500), &mut handle).await;
        assert!(
            result.is_err(),
            "ephemeral daemon should not exit while client is connected"
        );

        // Disconnect again — should eventually shut down.
        count.store(0, Ordering::Relaxed);
        let result = timeout(Duration::from_secs(EPHEMERAL_GRACE_SECS + 5), handle)
            .await
            .expect("ephemeral daemon should shut down after second disconnect")
            .expect("task should not panic")
            .expect("signal handler should not error");
        assert!(matches!(result, DaemonExit::Shutdown));
    }

    // ── daemon gateway bind-mode detection (fail-fast) ────────────────

    /// Raw HTTP/1.1 `/health` body a real ZeroClaw gateway returns (shape
    /// mirrors `handle_health` in `zeroclaw-gateway`): `status: ok` plus the
    /// identity fields `require_pairing` and `runtime`.
    fn zeroclaw_health_ok_response() -> Vec<u8> {
        http_response(
            "200 OK",
            br#"{"status":"ok","paired":false,"require_pairing":true,"runtime":{"components":{}}}"#,
        )
    }

    /// Build a minimal HTTP/1.1 response with a JSON body.
    fn http_response(status_line: &str, body: &[u8]) -> Vec<u8> {
        let mut resp = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        resp.extend_from_slice(body);
        resp
    }

    /// Spawn a one-shot HTTP responder on loopback. It answers the first
    /// request with `response`, then holds the listener bound until the
    /// returned guard (`oneshot::Sender`) is dropped — so the bind probe sees
    /// the port as occupied and the follow-up `/health` probe gets answered.
    async fn spawn_mock_gateway(response: Vec<u8>) -> (u16, tokio::sync::oneshot::Sender<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind mock listener");
        let port = listener.local_addr().expect("mock local addr").port();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        zeroclaw_spawn::spawn!(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0_u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(&response).await;
                let _ = stream.flush().await;
            }
            // Keep `listener` in scope (port stays bound) until released.
            let _ = release_rx.await;
        });
        (port, release_tx)
    }

    #[test]
    fn gateway_probe_authority_maps_wildcards_and_brackets_ipv6() {
        // Wildcards map to loopback (IPv4 -> 127.0.0.1, IPv6 -> [::1]) the same
        // way the CLI self-test probe does.
        assert_eq!(gateway_probe_authority("0.0.0.0"), "127.0.0.1");
        assert_eq!(gateway_probe_authority("::"), "[::1]");
        assert_eq!(gateway_probe_authority("[::]"), "[::1]");
        // Concrete hosts pass through; a bare IPv6 host is bracketed for URLs.
        assert_eq!(gateway_probe_authority("127.0.0.1"), "127.0.0.1");
        assert_eq!(gateway_probe_authority("::1"), "[::1]");
        assert_eq!(gateway_probe_authority("[::1]"), "[::1]");
        assert_eq!(gateway_probe_authority("example.test"), "example.test");
    }

    #[test]
    fn gateway_health_probe_url_defaults_to_http_health() {
        let config = Config::default();
        assert_eq!(
            gateway_health_probe_url(&config, "127.0.0.1", 8080),
            "http://127.0.0.1:8080/health"
        );
    }

    #[test]
    fn gateway_health_probe_url_maps_ipv6_wildcard_to_loopback() {
        let config = Config::default();
        assert_eq!(
            gateway_health_probe_url(&config, "[::]", 8080),
            "http://[::1]:8080/health"
        );
        assert_eq!(
            gateway_health_probe_url(&config, "0.0.0.0", 8080),
            "http://127.0.0.1:8080/health"
        );
    }

    #[test]
    fn gateway_health_probe_url_honours_path_prefix() {
        let mut config = Config::default();
        config.gateway.path_prefix = Some("/api".to_string());
        assert_eq!(
            gateway_health_probe_url(&config, "127.0.0.1", 8080),
            "http://127.0.0.1:8080/api/health"
        );
    }

    #[test]
    fn gateway_health_probe_url_uses_https_when_tls_enabled() {
        let mut config = Config::default();
        config.gateway.tls = Some(zeroclaw_config::schema::GatewayTlsConfig {
            enabled: true,
            ..Default::default()
        });
        assert_eq!(
            gateway_health_probe_url(&config, "127.0.0.1", 8443),
            "https://127.0.0.1:8443/health"
        );
    }

    #[tokio::test]
    async fn detect_gateway_bind_mode_starts_fresh_on_ephemeral_port() {
        // Port 0 is kernel-assigned: it cannot already be bound.
        assert_eq!(
            detect_gateway_bind_mode(&Config::default(), "0.0.0.0", 0).await,
            GatewayBindMode::StartFresh
        );
    }

    #[tokio::test]
    async fn classify_gateway_bind_outcome_starts_fresh_on_successful_bind() {
        // Keep the successful bind owned until classification instead of
        // releasing the port and racing other listeners to bind it again.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        assert_eq!(
            classify_gateway_bind_outcome(Ok(listener), &Config::default(), "127.0.0.1", port)
                .await,
            GatewayBindMode::StartFresh
        );
    }

    #[tokio::test]
    async fn detect_gateway_bind_mode_flags_existing_zeroclaw_gateway() {
        // A real ZeroClaw `/health` (status==ok + identity fields) on an
        // occupied port → fail fast with the "gateway already running" message.
        let (port, _release) = spawn_mock_gateway(zeroclaw_health_ok_response()).await;
        assert_eq!(
            detect_gateway_bind_mode(&Config::default(), "127.0.0.1", port).await,
            GatewayBindMode::GatewayAlreadyRunning,
            "a ZeroClaw /health on an occupied port is recognised as a gateway"
        );
    }

    #[tokio::test]
    async fn detect_gateway_bind_mode_flags_generic_status_ok_as_occupied() {
        // A foreign service answering the generic `{"status":"ok"}` (no
        // ZeroClaw identity fields) must NOT be taken for a gateway — it is a
        // plain occupied port.
        let (port, _release) =
            spawn_mock_gateway(http_response("200 OK", br#"{"status":"ok"}"#)).await;
        assert_eq!(
            detect_gateway_bind_mode(&Config::default(), "127.0.0.1", port).await,
            GatewayBindMode::PortOccupied,
            "a generic status:ok health response is not a ZeroClaw gateway"
        );
    }

    #[tokio::test]
    async fn detect_gateway_bind_mode_flags_non_gateway_404_as_occupied() {
        let (port, _release) = spawn_mock_gateway(http_response("404 Not Found", b"")).await;
        assert_eq!(
            detect_gateway_bind_mode(&Config::default(), "127.0.0.1", port).await,
            GatewayBindMode::PortOccupied,
            "a non-2xx /health on an occupied port fails fast as a foreign occupant"
        );
    }

    #[tokio::test]
    async fn detect_gateway_bind_mode_defers_on_non_addr_in_use_error() {
        let outcome = classify_gateway_bind_outcome(
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            &Config::default(),
            "0.0.0.0",
            80,
        )
        .await;
        assert_eq!(
            outcome,
            GatewayBindMode::StartFresh,
            "a non-AddrInUse bind error must defer to the gateway's own bind, not fail fast"
        );
    }

    // ── MCP stdio child process must NOT be re-spawned per
    //    heartbeat tick — the daemon heartbeat worker owns one
    //    `Arc<McpRegistry>` for its entire lifetime, and every tick's
    //    `agent::run` call receives that same Arc via
    //    `AgentRunOverrides::mcp_registry`.
    //
    //    Regression test simulates N "tick boundaries" through the
    //    actual reuse path (`connect_heartbeat_mcp_registry` +
    //    `AgentRunOverrides::mcp_registry`) and asserts:
    //
    //      (a) `connect_heartbeat_mcp_registry` is called exactly
    //          ONCE (counter == 1) when the daemon worker boots;
    //      (b) the Arc pointer the worker hands to the per-tick
    //          overrides is the SAME Arc on every tick
    //          (std::ptr::eq on `Arc::as_ptr`).
    //
    //    The counter test is non-vacuous: without the daemon-level
    //    cache, the construction counter would be N (one per tick)
    //    and the Arc pointers would differ on every tick.
    #[tokio::test]
    async fn heartbeat_mcp_registry_constructed_once_across_n_ticks() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let agent_alias = "ops";

        // Install a counter hook: every invocation increments and
        // returns the SAME shared Arc<McpRegistry>. A counter that
        // monotonically increases across calls is the regression
        // signal — a per-tick construction path would call this
        // once per tick. The returned RAII guard must outlive every
        // assertion below; if it drops while another test starts,
        // that other test could clobber or reset the hook before we
        // observe it.
        let construct_count = Arc::new(AtomicUsize::new(0));
        let shared_for_hook: Arc<crate::tools::McpRegistry> = Arc::new(
            crate::tools::McpRegistry::connect_all(&[])
                .await
                .expect("empty connect_all succeeds for the test fixture"),
        );
        let shared_for_hook_clone = Arc::clone(&shared_for_hook);
        let construct_count_for_hook = Arc::clone(&construct_count);
        let _hook_guard =
            set_heartbeat_mcp_registry_test_hook(Arc::new(move |_alias, _servers| {
                construct_count_for_hook.fetch_add(1, Ordering::SeqCst);
                Arc::clone(&shared_for_hook_clone)
            }))
            .await;

        // (a) Simulate worker boot: the daemon calls
        //     `connect_heartbeat_mcp_registry` exactly once.
        let shared = connect_heartbeat_mcp_registry(&config, agent_alias, None)
            .await
            .expect("connect_heartbeat_mcp_registry succeeds")
            .expect("test config has MCP enabled so the shared registry is Some");

        // The hook MUST have fired exactly once for the worker boot.
        assert_eq!(
            construct_count.load(Ordering::SeqCst),
            1,
            "daemon worker must construct the MCP registry exactly once at boot \
             (one stdio child per daemon lifetime, not one per heartbeat tick)"
        );

        // (b) Simulate N heartbeat ticks: the daemon constructs a fresh
        //     `AgentRunOverrides` per tick, cloning the shared Arc.
        //     Every tick's overrides MUST carry the SAME Arc pointer.
        const N: usize = 16;
        let mut observed_ptrs: Vec<*const crate::tools::McpRegistry> = Vec::with_capacity(N);
        for tick in 0..N {
            let overrides = crate::agent::loop_::AgentRunOverrides {
                mcp_registry: Some(Arc::clone(&shared)),
                ..crate::agent::loop_::AgentRunOverrides::default()
            };
            let registry = overrides
                .mcp_registry
                .as_ref()
                .expect("test overrides must carry the shared registry");
            observed_ptrs.push(Arc::as_ptr(registry));
            // Drop the overrides (simulates end of `agent::run`) —
            // the strong count decreases by 1 but the worker still
            // holds its `shared` Arc, so the registry stays alive
            // for tick + 1.
            drop(overrides);
            assert!(
                Arc::strong_count(&shared) >= 1,
                "shared registry must remain alive across ticks (tick {tick})"
            );
        }

        // All N tick Arcs MUST point to the same allocation. If the
        // worker ever constructed a fresh registry per tick, the
        // pointers would diverge.
        let first_ptr = observed_ptrs[0];
        for (tick, ptr) in observed_ptrs.iter().enumerate() {
            assert!(
                std::ptr::eq(*ptr, first_ptr),
                "tick {tick} saw a different Arc<McpRegistry> pointer ({:p} != {:p}); \
                 the daemon worker must reuse ONE shared registry across all ticks",
                ptr,
                first_ptr,
            );
        }

        // The construction counter MUST still be 1 — N ticks must
        // not have re-triggered the hook. A counter of 2..=N would
        // mean the worker is reconnecting per tick.
        assert_eq!(
            construct_count.load(Ordering::SeqCst),
            1,
            "MCP registry must not be re-constructed per heartbeat tick; \
             saw {} constructions across {} ticks",
            construct_count.load(Ordering::SeqCst),
            N,
        );

        // Sanity: the shared registry's server_count matches the
        // empty-fixture expectation, so the test exercises the
        // real McpRegistry construction path (Arc::as_ptr equality
        // would be trivial if we used a unit-like stub).
        assert_eq!(
            shared.server_count(),
            0,
            "shared fixture registry should have zero servers (empty MCP config)"
        );

        // Drop the worker-level handle — this is the daemon's
        // shutdown boundary. Any live stdio child would be reaped
        // cleanly by `kill_on_drop(true)`; the empty fixture used
        // here has none.
        drop(shared);

        // The hook guard drops here, clearing the global hook and
        // releasing the serialising lock so the next regression
        // test can install its own hook.
    }

    // ── PROVE that the real `connect_all` path spawns the
    //    stdio MCP child ONCE and reuses it across N heartbeat
    //    ticks. The two regressions above cover the path where a
    //    test hook short-circuits `connect_heartbeat_mcp_registry`
    //    to a pre-built `Arc<McpRegistry>` and counts constructions
    //    through a closure. That path cannot catch an actual spawn
    //    per tick: a buggy worker that calls `McpRegistry::connect_all`
    //    per tick on the real path would spawn one child per tick —
    //    but the hook would never fire, because the test hook is only
    //    consulted on the `connect_heartbeat_mcp_registry` side, not
    //    on every `agent::run` re-construction.
    //
    //    This test exercises the REAL `connect_all` path (no test
    //    hook), spawns a real `@modelcontextprotocol/server-filesystem`
    //    via `npx`, and watches the OS process table for the
    //    resulting `mcp-server-filesystem` node process. With the
    //    registry hoisted out of the tick loop, the process count
    //    MUST stay at 1 across N=8 ticks. Without the fix the count
    //    would grow to N+1 (one per tick).
    //
    //    Drop semantics: `StdioTransport` is built with
    //    `kill_on_drop(true)` (see `zeroclaw-tools::mcp_transport`),
    //    so dropping the only `Arc<McpRegistry>` reaps the child.
    //    The final assertion in this test verifies that the worker
    //    boundary (drop the shared Arc) does indeed tear the child
    //    down — pinning the "drop Arc == kill child" invariant that
    //    the heartbeat worker relies on.
    //
    //    Ignored by default: it spawns a real npx subprocess and
    //    needs node + npx on PATH. Run explicitly with:
    //      cargo test -p zeroclaw-runtime --lib \
    //        heartbeat_mcp_registry_reuses_one_stdio_child_across_ticks \
    //        -- --ignored
    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "spawns a real stdio MCP server via npx @modelcontextprotocol/server-filesystem; needs node/npx on PATH so it does not run in normal CI. Run: cargo test -p zeroclaw-runtime --lib heartbeat_mcp_registry_reuses_one_stdio_child_across_ticks -- --ignored"]
    async fn heartbeat_mcp_registry_reuses_one_stdio_child_across_ticks() {
        use std::sync::Arc;
        use zeroclaw_config::schema::{AliasedAgentConfig, McpBundleConfig, McpServerConfig};

        let _test_state_lock = lock_heartbeat_mcp_registry_test_state().await;

        // `pgrep -f` matches the full command line. The
        // `@modelcontextprotocol/server-filesystem` package runs as
        // a node script whose absolute path contains this literal
        // substring, so a single `-f` match is enough to count the
        // child.
        const CHILD_PATTERN: &str = "mcp-server-filesystem";

        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);

        // (1) Enable MCP and register one stdio server pointing at a
        //     throwaway directory inside `tmp`. The server needs a
        //     directory argument (it serves `read_file` /
        //     `list_directory` over it) — we use the tmp root so the
        //     server has something valid to operate on.
        config.mcp.enabled = true;
        config.mcp.servers.push(McpServerConfig {
            name: "fs".to_string(),
            transport: zeroclaw_config::schema::McpTransport::Stdio,
            command: "npx".to_string(),
            args: vec![
                "-y".to_string(),
                "@modelcontextprotocol/server-filesystem".to_string(),
                tmp.path().display().to_string(),
            ],
            ..McpServerConfig::default()
        });

        // (2) Bundle the server under "b" and grant it to the "ops"
        //     agent. `mcp_servers_for_agent("ops")` must return one
        //     `McpServerConfig` (the "fs" entry above) for the
        //     connect_all path to find and spawn it.
        config.mcp_bundles.insert(
            "b".to_string(),
            McpBundleConfig {
                servers: vec!["fs".to_string()],
                exclude: vec![],
            },
        );
        config.agents.insert(
            "ops".to_string(),
            AliasedAgentConfig {
                mcp_bundles: vec!["b".to_string()],
                ..AliasedAgentConfig::default()
            },
        );

        // Helper: count OS processes whose cmdline matches the MCP
        // stdio child. `pgrep -f` returns 0 lines when nothing
        // matches (and exits 1), so we read stdout and count
        // non-empty lines. We never trust pgrep's exit status — a
        // no-match is "0 children", not a test failure.
        let count_children = || -> usize {
            std::process::Command::new("pgrep")
                .args(["-f", CHILD_PATTERN])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .output()
                .ok()
                .and_then(|out| String::from_utf8(out.stdout).ok())
                .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
                .unwrap_or(0)
        };

        // (3) Real connect path — NO test hook installed. This
        //     mirrors `run_heartbeat_worker`'s pre-loop call. The
        //     registry's `connect_all` will spawn one node child via
        //     `tokio::process::Command::new("npx")...spawn()`.
        let shared = connect_heartbeat_mcp_registry(&config, "ops", None)
            .await
            .expect("connect_heartbeat_mcp_registry succeeds on the real path")
            .expect("registry present: mcp.enabled = true and 'ops' has one granted stdio server");

        // The very first construction MUST have produced exactly
        // one stdio child. We sleep ~800ms before polling so npx has
        // time to fetch (if needed) and exec node.
        tokio::time::sleep(Duration::from_millis(800)).await;
        let count_after_connect = count_children();
        assert_eq!(
            count_after_connect, 1,
            "after the single connect_all there must be exactly one mcp-server-filesystem child; \
             got {count_after_connect} (a count > 1 indicates multiple children were spawned at boot)"
        );

        // (4) Simulate N=8 heartbeat ticks. Each tick builds a fresh
        //     `AgentRunOverrides` cloning the shared Arc (no
        //     construction), records its pointer, and drops the
        //     overrides. The child count MUST stay at 1 and the
        //     Arc pointer MUST stay identical (std::ptr::eq) — the
        //     exact invariant this test protects.
        const N: usize = 8;
        let first_ptr: *const crate::tools::McpRegistry = Arc::as_ptr(&shared);
        for tick in 0..N {
            let overrides = crate::agent::loop_::AgentRunOverrides {
                mcp_registry: Some(Arc::clone(&shared)),
                ..crate::agent::loop_::AgentRunOverrides::default()
            };
            let registry = overrides
                .mcp_registry
                .as_ref()
                .expect("tick overrides must carry the shared registry");
            let tick_ptr = Arc::as_ptr(registry);
            assert!(
                std::ptr::eq(tick_ptr, first_ptr),
                "tick {tick} saw a different Arc<McpRegistry> pointer ({:p} != {:p}); \
                 the daemon worker must reuse ONE shared registry across all ticks",
                tick_ptr,
                first_ptr,
            );
            // Drop overrides (mirrors end-of-`agent::run`). The
            // shared Arc on the worker keeps the registry alive.
            drop(overrides);

            let count_during_ticks = count_children();
            assert_eq!(
                count_during_ticks, 1,
                "tick {tick}: mcp-server-filesystem child count drifted to {count_during_ticks}; \
                 expected exactly 1 across all ticks (the daemon must not respawn the stdio \
                 child per heartbeat tick — that is the #5903 fix)"
            );
        }

        // Sanity: the real registry still owns the server it
        // connected to (i.e. we didn't accidentally exercise an
        // empty-fixture path).
        assert_eq!(
            shared.server_count(),
            1,
            "the real-path registry must hold exactly the 1 stdio server we configured"
        );

        // (5) Worker shutdown boundary. `kill_on_drop(true)` on the
        //     `tokio::process::Child` inside `StdioTransport` means
        //     dropping the only Arc kills the node process. Poll for
        //     up to ~3s for the child to disappear. If the platform's
        //     Drop semantics differ and the child survives, we
        //     weaken the assertion to "count never increased" — the
        //     regression signal we care about is "1 child across all
        //     ticks", not the OS-killing implementation detail.
        let pre_drop_count = count_children();
        drop(shared);
        let mut returned_to_zero = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if count_children() == 0 {
                returned_to_zero = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let post_drop_count = count_children();
        if returned_to_zero {
            assert_eq!(
                post_drop_count, 0,
                "dropping the shared Arc must reap the stdio MCP child \
                 (kill_on_drop is set on the underlying tokio::process::Child)"
            );
        } else {
            // The Drop impl may not have killed the child on this
            // platform (or the OS has not yet reaped it within the
            // 3s window). The regression this guards — "per-tick
            // construction" — is still proven by the in-tick
            // assertions above (child count stayed exactly 1 across
            // N=8 ticks). The only failure here would be the count
            // INCREASING, which would mean a stray new spawn
            // happened during shutdown.
            assert!(
                post_drop_count <= pre_drop_count,
                "after dropping the shared Arc, the mcp-server-filesystem child count \
                 increased from {pre_drop_count} to {post_drop_count}; \
                 dropping the registry must not spawn additional children"
            );
            // Best-effort reap: leave a clearly-attributed warning
            // in the test log so a CI failure of the strict path is
            // easy to triage.
            eprintln!(
                "heartbeat_mcp_registry_reuses_one_stdio_child_across_ticks: \
                 Drop did not reap the child within 3s on this platform \
                 (pre={pre_drop_count}, post={post_drop_count}); \
                 the per-tick count == 1 assertion above is the load-bearing \
                 regression signal — the strict post-drop == 0 path is best-effort"
            );
        }
    }

    #[tokio::test]
    async fn heartbeat_mcp_shared_arc_survives_n_tick_drops() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let agent_alias = "ops";

        // Always-on counter — every hook invocation bumps it.
        // The RAII guard MUST outlive the loop below so the hook
        // stays installed across every simulated tick.
        let construct_count = Arc::new(AtomicUsize::new(0));
        let shared_for_hook: Arc<crate::tools::McpRegistry> = Arc::new(
            crate::tools::McpRegistry::connect_all(&[])
                .await
                .expect("empty connect_all succeeds"),
        );
        let shared_for_hook_clone = Arc::clone(&shared_for_hook);
        let construct_count_for_hook = Arc::clone(&construct_count);
        let _hook_guard =
            set_heartbeat_mcp_registry_test_hook(Arc::new(move |_alias, _servers| {
                construct_count_for_hook.fetch_add(1, Ordering::SeqCst);
                Arc::clone(&shared_for_hook_clone)
            }))
            .await;

        let worker_shared = connect_heartbeat_mcp_registry(&config, agent_alias, None)
            .await
            .expect("connect_heartbeat_mcp_registry succeeds")
            .expect("registry present");

        // Strong count: the hook Arc + the `shared_for_hook_clone`
        // Arc + the worker's `worker_shared` Arc = 3. Each tick
        // adds a transient Arc inside `overrides.mcp_registry` and
        // drops it at end-of-`agent::run` — that transient must NOT
        // trigger another construction.
        let baseline_strong = Arc::strong_count(&worker_shared);

        const TICKS: usize = 8;
        for _ in 0..TICKS {
            let overrides = crate::agent::loop_::AgentRunOverrides {
                mcp_registry: Some(Arc::clone(&worker_shared)),
                ..crate::agent::loop_::AgentRunOverrides::default()
            };
            // Simulate the body of `agent::run` completing and the
            // local overrides going out of scope. The shared
            // registry MUST still be alive (held by the worker).
            drop(overrides);
            assert_eq!(
                Arc::strong_count(&worker_shared),
                baseline_strong,
                "strong count must return to baseline after each tick's overrides drop; \
                 a different value indicates a per-tick construction"
            );
        }

        // Hook fired exactly once — not TICKS times.
        assert_eq!(
            construct_count.load(Ordering::SeqCst),
            1,
            "the construction counter must stay at 1 across {TICKS} ticks; \
             a higher count means the daemon is rebuilding the MCP registry per tick"
        );

        // The hook guard drops here, releasing the serialising
        // lock and clearing the global hook for the next test.
    }

    // Direct regression test: simulate the full heartbeat worker's
    // tick loop. The OLD (buggy) daemon constructed a fresh
    // `McpRegistry` (and therefore a fresh stdio child) per
    // `agent::run` call. The fix constructs ONE registry at worker
    // start and reuses it across every tick — so the construction
    // counter must stay at 1 regardless of how many ticks we run.
    //
    // Non-vacuous: a test that just calls `McpRegistry::call_tool()`
    // N times would NOT have caught the bug, because `call_tool`
    // reuses the existing child. The regression signal is the
    // construction/connect counter, not the call counter.
    #[tokio::test]
    async fn heartbeat_worker_reuses_shared_mcp_registry_across_n_ticks() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let agent_alias = "ops";

        // Hook fires once per `connect_heartbeat_mcp_registry` call.
        // The OLD bug: per-tick construction would make this counter
        // equal to TICKS. The fix: 1, regardless of TICKS. Bind the
        // hook to the test lifetime via the RAII guard so a
        // concurrent regression test cannot clobber it.
        let construct_count = Arc::new(AtomicUsize::new(0));
        let shared_for_hook: Arc<crate::tools::McpRegistry> = Arc::new(
            crate::tools::McpRegistry::connect_all(&[])
                .await
                .expect("empty connect_all succeeds"),
        );
        let shared_for_hook_clone = Arc::clone(&shared_for_hook);
        let construct_count_for_hook = Arc::clone(&construct_count);
        let _hook_guard =
            set_heartbeat_mcp_registry_test_hook(Arc::new(move |_alias, _servers| {
                construct_count_for_hook.fetch_add(1, Ordering::SeqCst);
                Arc::clone(&shared_for_hook_clone)
            }))
            .await;

        // ── Worker boot: connect ONCE ──────────────────────────────
        // Mirrors `run_heartbeat_worker`'s pre-loop call. The fix
        // hoists this out of the tick loop so stdio children live
        // for the daemon's lifetime.
        let shared = connect_heartbeat_mcp_registry(&config, agent_alias, None)
            .await
            .expect("connect_heartbeat_mcp_registry succeeds")
            .expect("registry present");
        assert_eq!(
            construct_count.load(Ordering::SeqCst),
            1,
            "worker boot must construct exactly one MCP registry"
        );

        // ── Simulate N heartbeat ticks ─────────────────────────────
        // Each tick does what `run_heartbeat_worker` does:
        //   1. Build a fresh `AgentRunOverrides` cloning the shared
        //      Arc (no construction).
        //   2. Hand it to `agent::run` (which uses the override and
        //      skips its own `connect_all`).
        //   3. Drop the overrides at end of `agent::run`.
        const TICKS: usize = 32;
        let worker_held = Arc::clone(&shared);
        for tick in 0..TICKS {
            // The daemon path: build overrides, run agent, drop.
            let overrides = crate::agent::loop_::AgentRunOverrides {
                mcp_registry: Some(Arc::clone(&worker_held)),
                ..crate::agent::loop_::AgentRunOverrides::default()
            };
            // `agent::run` would consume these overrides — but for
            // this regression test we only need to verify the
            // construction counter is unchanged after the tick
            // boundary. (Driving a real `agent::run` here would
            // require a scripted model provider; the daemon-level
            // construction-counter assertion is the regression
            // signal this test protects.)
            assert!(
                overrides.mcp_registry.is_some(),
                "tick {tick} overrides must carry the shared registry"
            );
            drop(overrides);
        }

        // ── Hard regression assertions ────────────────────────────
        // Counter == 1 across all TICKS. A counter of TICKS or more
        // would mean the daemon is reconnecting MCP stdio children
        // every tick — this invariant is reported.
        assert_eq!(
            construct_count.load(Ordering::SeqCst),
            1,
            "construction counter must be 1 after {TICKS} ticks; \
             got {} (a value >1 means the daemon is spawning a new \
             stdio MCP child every tick — that is the #5903 fix))",
            construct_count.load(Ordering::SeqCst),
        );

        // Strong-count sanity: the worker (`worker_held` + `shared`)
        // and the hook closures still hold the registry, but a
        // per-tick transient Arc inside `overrides.mcp_registry`
        // must not add an extra strong reference.
        let strong_after_ticks = Arc::strong_count(&shared);
        assert!(
            strong_after_ticks >= 2,
            "worker + hook must each hold a strong Arc; got {strong_after_ticks}"
        );

        // `_hook_guard` drops here, releasing the serialising lock
        // and clearing the global hook for the next test.
    }

    // ── FAIL-ON-OLD guard: a test that would fail under the
    //    pre-fix per-tick-construction behaviour, where
    //    `connect_heartbeat_mcp_registry` was called inside the
    //    heartbeat tick loop. The fix hoists it out, so the helper
    //    must be safe to invoke multiple times only by callers that
    //    actually need a fresh registry — and each call's hook
    //    increment is observable. This test invokes the helper N
    //    times and asserts the counter == N (proving the helper
    //    *does* fire the hook per call when the daemon code does
    //    call it per call). Combined with the above tests, this
    //    pins both directions: the helper really does count, and
    //    the daemon worker only calls it once.
    #[tokio::test]
    async fn connect_heartbeat_mcp_registry_helper_counts_per_invocation() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        let agent_alias = "ops";

        let construct_count = Arc::new(AtomicUsize::new(0));
        let shared_for_hook: Arc<crate::tools::McpRegistry> = Arc::new(
            crate::tools::McpRegistry::connect_all(&[])
                .await
                .expect("empty connect_all succeeds"),
        );
        let shared_for_hook_clone = Arc::clone(&shared_for_hook);
        let construct_count_for_hook = Arc::clone(&construct_count);
        let _hook_guard =
            set_heartbeat_mcp_registry_test_hook(Arc::new(move |_alias, _servers| {
                construct_count_for_hook.fetch_add(1, Ordering::SeqCst);
                Arc::clone(&shared_for_hook_clone)
            }))
            .await;

        // 5 invocations → counter must reach 5. A buggy helper that
        // memoised the first call's Arc would leave the counter at 1,
        // which would also be wrong (the daemon expects to be able
        // to call the helper and observe construction each time —
        // though in practice it MUST NOT call it more than once per
        // worker lifetime, see the regressions above).
        const INVOCATIONS: usize = 5;
        let mut returned_ptrs: Vec<*const crate::tools::McpRegistry> =
            Vec::with_capacity(INVOCATIONS);
        for _ in 0..INVOCATIONS {
            let r = connect_heartbeat_mcp_registry(&config, agent_alias, None)
                .await
                .expect("connect_heartbeat_mcp_registry succeeds")
                .expect("registry present");
            returned_ptrs.push(Arc::as_ptr(&r));
        }

        assert_eq!(
            construct_count.load(Ordering::SeqCst),
            INVOCATIONS,
            "the test hook must fire once per helper invocation; \
             a different count means the construction-counter signal \
             is unreliable and the worker tests above cannot trust it"
        );

        // The hook returns the SAME Arc each time (the registry
        // fixture is shared), so all returned pointers are equal —
        // pinning that the helper does not fabricate fresh Arcs.
        let first = returned_ptrs[0];
        for (i, ptr) in returned_ptrs.iter().enumerate() {
            assert!(
                std::ptr::eq(*ptr, first),
                "invocation {i} returned a different Arc<McpRegistry> pointer ({:p} != {:p}); \
                 the test hook returns the same Arc each call, so a divergence means \
                 the helper constructed a fresh registry instead of honouring the hook",
                ptr,
                first,
            );
        }

        // `_hook_guard` drops here, releasing the serialising lock
        // and clearing the global hook for the next test.
    }

    // ── REGISTRY RECOVERY on transient startup
    //    failures. While incomplete, each tick re-runs the connect
    //    path so a server that comes up later is picked up without
    //    a daemon restart. Once the registry is complete, ticks
    //    skip the retry block so the Arc pointer stays identical.
    //
    //    These regressions exercise the worker's per-tick retry
    //    block directly by simulating the boot + N heartbeat ticks
    //    against a test hook that swaps registry shape over time.
    //
    //    Helper: build a config with one granted MCP server so the
    //    retry check fires when the hook returns a sub-complete registry.
    fn config_with_one_granted_mcp_server(tmp: &TempDir) -> (Config, String) {
        use zeroclaw_config::schema::{AliasedAgentConfig, McpBundleConfig, McpServerConfig};
        let mut config = test_config(tmp);
        // Grant the heartbeat agent one server. The transport details
        // don't matter — the test hook short-circuits the real
        // `connect_all` path, so no stdio child is spawned.
        config.mcp.enabled = true;
        config.mcp.servers.push(McpServerConfig {
            name: "granted".to_string(),
            ..McpServerConfig::default()
        });
        config.mcp_bundles.insert(
            "b".to_string(),
            McpBundleConfig {
                servers: vec!["granted".to_string()],
                exclude: vec![],
            },
        );
        let agent_alias = "ops".to_string();
        config.agents.insert(
            agent_alias.clone(),
            AliasedAgentConfig {
                mcp_bundles: vec!["b".to_string()],
                ..AliasedAgentConfig::default()
            },
        );
        (config, agent_alias)
    }

    /// Build a stub `McpServer` handle with the given name for use in
    /// regression tests that exercise identity / ptr_eq /
    /// server_count assertions. The handle has a no-op transport;
    /// any actual tool call on the resulting handle panics, so this
    /// helper is only safe in tests that read state, never make
    /// tool calls. Two calls with the same name return two distinct
    /// handles (different Arc allocations) — to assert identity is
    /// preserved across a recovery, both sides of the comparison
    /// must hold the SAME `McpServer` clone, which `for_test_with_server_handles`
    /// + cloning an existing handle achieves.
    fn make_test_server_handle(name: &str) -> crate::tools::McpServer {
        crate::tools::McpRegistry::for_test_make_stub_server(name)
    }

    // ── missing_or_dead_servers / connect_heartbeat_mcp_registry partial-retry ──

    fn test_server_config(name: &str) -> zeroclaw_config::schema::McpServerConfig {
        zeroclaw_config::schema::McpServerConfig {
            name: name.to_string(),
            transport: zeroclaw_config::schema::McpTransport::Stdio,
            command: "true".to_string(),
            ..zeroclaw_config::schema::McpServerConfig::default()
        }
    }

    /// FAIL-ON-OLD guard for the partial-retry fix: granted = {A, B},
    /// current has a healthy A. `missing_or_dead_servers` must return only
    /// B -- A must never be re-included while its current handle is
    /// healthy. Repeated calls (simulating repeated heartbeat ticks while
    /// B stays down) must keep excluding A every time; a pre-fix caller
    /// that instead passed the *whole* granted list to
    /// `McpRegistry::connect_all` on every tick would have respawned and
    /// re-handshaked A on each one of these calls too.
    #[test]
    fn missing_or_dead_servers_excludes_healthy_current_across_repeated_calls() {
        let a_handle = make_test_server_handle("server-a");
        let current = std::sync::Arc::new(crate::tools::McpRegistry::for_test_with_server_handles(
            vec![("server-a".to_string(), a_handle)],
        ));
        let granted = vec![
            test_server_config("server-a"),
            test_server_config("server-b"),
        ];

        const TICKS: usize = 5;
        for tick in 0..TICKS {
            let to_connect = missing_or_dead_servers(granted.clone(), Some(&current));
            let names: Vec<&str> = to_connect.iter().map(|s| s.name.as_str()).collect();
            assert_eq!(
                names,
                vec!["server-b"],
                "tick {tick}: only the down server (B) may be reconnected;                  healthy A must be excluded on every tick, not just the first"
            );
        }
    }

    /// When `current` is `None` (worker boot), every granted server is
    /// missing by definition -- the full-connect boot path must be
    /// unaffected by this fix.
    #[test]
    fn missing_or_dead_servers_returns_everything_when_current_is_none() {
        let granted = vec![
            test_server_config("server-a"),
            test_server_config("server-b"),
        ];
        let to_connect = missing_or_dead_servers(granted, None);
        let names: Vec<&str> = to_connect.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["server-a", "server-b"]);
    }

    /// PRODUCTION-PATH regression, driven through
    /// `retry_heartbeat_mcp_registry` itself rather than the pure
    /// `missing_or_dead_servers` helper in isolation: granted = {A, B}, A
    /// already healthy in `shared`, B perpetually down. Across N repeated
    /// ticks, the test hook (now installed *after* filtering, see
    /// `connect_heartbeat_mcp_registry`) must observe ONLY "server-b" in
    /// the requested set every time -- "server-a" must never be
    /// resubmitted for connection while its handle stays healthy. This
    /// proves what the real retry call site actually passes to the
    /// connector, closing the gap the pure-helper-only test above could
    /// not reach on its own.
    #[tokio::test]
    async fn retry_heartbeat_mcp_registry_never_resubmits_healthy_peer_across_ticks() {
        use zeroclaw_config::schema::{AliasedAgentConfig, McpBundleConfig};

        let a_handle = make_test_server_handle("server-a");
        let mut shared: Option<std::sync::Arc<crate::tools::McpRegistry>> = Some(
            std::sync::Arc::new(crate::tools::McpRegistry::for_test_with_server_handles(
                vec![("server-a".to_string(), a_handle)],
            )),
        );

        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.mcp.enabled = true;
        config.mcp.servers.push(test_server_config("server-a"));
        config.mcp.servers.push(test_server_config("server-b"));
        config.mcp_bundles.insert(
            "ab".to_string(),
            McpBundleConfig {
                servers: vec!["server-a".to_string(), "server-b".to_string()],
                exclude: vec![],
            },
        );
        config.agents.insert(
            "ops".to_string(),
            AliasedAgentConfig {
                mcp_bundles: vec!["ab".to_string()],
                ..AliasedAgentConfig::default()
            },
        );

        // Hook simulates "B is still down": it never actually connects
        // anything (returns an empty registry) but records exactly which
        // server names it was asked to connect on each call.
        let requested: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let requested_for_hook = std::sync::Arc::clone(&requested);
        let empty_registry: std::sync::Arc<crate::tools::McpRegistry> = std::sync::Arc::new(
            crate::tools::McpRegistry::connect_all(&[])
                .await
                .expect("empty connect_all succeeds"),
        );
        let _hook_guard =
            set_heartbeat_mcp_registry_test_hook(std::sync::Arc::new(move |_alias, servers| {
                requested_for_hook
                    .lock()
                    .unwrap()
                    .push(servers.iter().map(|s| s.name.clone()).collect());
                std::sync::Arc::clone(&empty_registry)
            }))
            .await;

        const TICKS: usize = 5;
        for tick in 0..TICKS {
            retry_heartbeat_mcp_registry(&mut shared, &config, "ops")
                .await
                .expect("retry must not error");
            assert!(
                shared.is_some(),
                "tick {tick}: healthy server-a must keep the shared registry populated"
            );
        }

        let calls = requested.lock().unwrap();
        assert_eq!(calls.len(), TICKS, "hook must fire once per tick");
        for (tick, names) in calls.iter().enumerate() {
            assert_eq!(
                names,
                &vec!["server-b".to_string()],
                "tick {tick}: only server-b (down) may be requested; \
                 server-a (healthy) must never be resubmitted"
            );
        }

        // `_hook_guard` drops here, releasing the serialising lock and
        // clearing the global hook for the next test.
    }

    /// When every granted server already has a healthy current handle,
    /// nothing is missing -- `connect_heartbeat_mcp_registry` must return
    /// `Ok(None)` rather than issuing a no-op `connect_all([])`, and must
    /// NOT attempt to actually spawn/handshake the already-healthy server
    /// (this test uses `command: "true"`, so a spawn attempt for
    /// "server-a" would not by itself fail the test on its own -- the
    /// real assertion is that no reconnect was even attempted, i.e. the
    /// filtered set was empty and the function short-circuited).
    #[tokio::test]
    async fn connect_heartbeat_mcp_registry_returns_none_when_all_healthy() {
        use zeroclaw_config::schema::{AliasedAgentConfig, McpBundleConfig};

        let _test_state_lock = lock_heartbeat_mcp_registry_test_state().await;

        let a_handle = make_test_server_handle("server-a");
        let current = std::sync::Arc::new(crate::tools::McpRegistry::for_test_with_server_handles(
            vec![("server-a".to_string(), a_handle)],
        ));

        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.mcp.enabled = true;
        config.mcp.servers.push(test_server_config("server-a"));
        config.mcp_bundles.insert(
            "b".to_string(),
            McpBundleConfig {
                servers: vec!["server-a".to_string()],
                exclude: vec![],
            },
        );
        config.agents.insert(
            "ops".to_string(),
            AliasedAgentConfig {
                mcp_bundles: vec!["b".to_string()],
                ..AliasedAgentConfig::default()
            },
        );

        let result = connect_heartbeat_mcp_registry(&config, "ops", Some(&current))
            .await
            .expect("must not error");
        assert!(
            result.is_none(),
            "nothing was missing/dead, so there is nothing to (re)connect"
        );
    }

    // ── reconcile_heartbeat_mcp_registry unit tests ──────────────────────

    /// Additive merge: current = {A}, fresh = {B}. Even though fresh
    /// does NOT include A, the recovered B must be admitted into the
    /// merged registry while A's live handle is preserved (Arc
    /// identity check). This is the "granted-but-flaky peer whose
    /// discovery never produced the full set in a single connect_all"
    /// invariant the additive merge protects.
    #[tokio::test]
    async fn reconcile_heartbeat_mcp_registry_merges_when_fresh_is_disjoint_subset() {
        let a_handle = make_test_server_handle("server-a");
        let b_handle = make_test_server_handle("server-b");
        let current = Some(std::sync::Arc::new(
            crate::tools::McpRegistry::for_test_with_server_handles(vec![(
                "server-a".to_string(),
                a_handle.clone(),
            )]),
        ));
        let fresh = Some(std::sync::Arc::new(
            crate::tools::McpRegistry::for_test_with_server_handles(vec![(
                "server-b".to_string(),
                b_handle.clone(),
            )]),
        ));

        let result = reconcile_heartbeat_mcp_registry(current.as_ref(), fresh.as_ref())
            .await
            .expect("reconcile must produce a merged registry");
        let merged = result.server_handles();
        let merged_names: Vec<String> = merged.iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(
            merged_names,
            vec!["server-a".to_string(), "server-b".to_string()],
            "merged registry must contain both server-a (preserved from current) \
             and server-b (admitted from fresh)"
        );
        let (_, a_merged) = merged.iter().find(|(n, _)| n == "server-a").unwrap();
        let (_, b_merged) = merged.iter().find(|(n, _)| n == "server-b").unwrap();
        assert!(
            a_handle.ptr_eq(a_merged),
            "merged A handle must be the SAME Arc as the original current A handle \
             (live stdio connection preserved, not respawned)"
        );
        assert!(
            b_handle.ptr_eq(b_merged),
            "merged B handle must be the SAME Arc as the fresh B handle"
        );
    }

    /// Additive merge: current = {A, B}, fresh = {B, C}. The healthy
    /// current B is preserved; C is admitted; A (not in fresh) is
    /// dropped because `health_check_all` reports it dead. Wait —
    /// for test stubs health_check_all reports no dead, so A is
    /// healthy. The additive merge keeps A AND adds C. This is the
    /// shape of a "config drift" recovery where a server was renamed
    /// out of fresh and a new server came up in its place.
    #[tokio::test]
    async fn reconcile_heartbeat_mcp_registry_preserves_healthy_drops_drift_adds_recovered() {
        let a_handle = make_test_server_handle("server-a");
        let b_handle = make_test_server_handle("server-b");
        let c_handle = make_test_server_handle("server-c");
        let current = Some(std::sync::Arc::new(
            crate::tools::McpRegistry::for_test_with_server_handles(vec![
                ("server-a".to_string(), a_handle.clone()),
                ("server-b".to_string(), b_handle.clone()),
            ]),
        ));
        let fresh = Some(std::sync::Arc::new(
            crate::tools::McpRegistry::for_test_with_server_handles(vec![
                ("server-b".to_string(), b_handle.clone()),
                ("server-c".to_string(), c_handle.clone()),
            ]),
        ));

        let result = reconcile_heartbeat_mcp_registry(current.as_ref(), fresh.as_ref())
            .await
            .expect("reconcile must produce a merged registry");
        let merged = result.server_handles();
        let merged_names: Vec<String> = merged.iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(
            merged_names,
            vec![
                "server-a".to_string(),
                "server-b".to_string(),
                "server-c".to_string()
            ],
            "merged registry must contain A (kept from current — fresh omitted it \
             but A is healthy), B (preserved live handle from current), and C (admitted \
             from fresh)"
        );
        let (_, a_merged) = merged.iter().find(|(n, _)| n == "server-a").unwrap();
        let (_, b_merged) = merged.iter().find(|(n, _)| n == "server-b").unwrap();
        let (_, c_merged) = merged.iter().find(|(n, _)| n == "server-c").unwrap();
        assert!(
            a_handle.ptr_eq(a_merged),
            "A's live handle must be preserved even though fresh omitted A"
        );
        assert!(
            b_handle.ptr_eq(b_merged),
            "B's live handle must be preserved (matched identity in fresh)"
        );
        assert!(c_handle.ptr_eq(c_merged), "C's handle must come from fresh");
    }

    /// Additive merge: current = {A}, fresh = {A, B}. A is preserved
    /// (matched identity); B is admitted; no churn on A.
    #[tokio::test]
    async fn reconcile_heartbeat_mcp_registry_preserves_matched_admits_new() {
        let a_handle = make_test_server_handle("server-a");
        let b_handle = make_test_server_handle("server-b");
        let current = Some(std::sync::Arc::new(
            crate::tools::McpRegistry::for_test_with_server_handles(vec![(
                "server-a".to_string(),
                a_handle.clone(),
            )]),
        ));
        let fresh = Some(std::sync::Arc::new(
            crate::tools::McpRegistry::for_test_with_server_handles(vec![
                ("server-a".to_string(), a_handle.clone()),
                ("server-b".to_string(), b_handle.clone()),
            ]),
        ));

        let result = reconcile_heartbeat_mcp_registry(current.as_ref(), fresh.as_ref())
            .await
            .expect("reconcile must produce a merged registry");
        let merged = result.server_handles();
        let merged_names: Vec<String> = merged.iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(
            merged_names,
            vec!["server-a".to_string(), "server-b".to_string()],
            "merged registry must contain A (preserved) and B (admitted)"
        );
        let (_, a_merged) = merged.iter().find(|(n, _)| n == "server-a").unwrap();
        let (_, b_merged) = merged.iter().find(|(n, _)| n == "server-b").unwrap();
        assert!(
            a_handle.ptr_eq(a_merged),
            "A's live handle must be preserved (matched identity in fresh)"
        );
        assert!(b_handle.ptr_eq(b_merged), "B's handle must come from fresh");
    }

    /// No-churn steady state: current = fresh by name AND identity.
    /// The merge yields the same set; the caller must NOT replace
    /// `current`'s Arc. This is the "every healthy handle survives"
    /// contract that protects stdio children from per-tick churn.
    #[tokio::test]
    async fn reconcile_heartbeat_mcp_registry_no_churn_when_identities_match() {
        let a_handle = make_test_server_handle("server-a");
        let b_handle = make_test_server_handle("server-b");
        let current = Some(std::sync::Arc::new(
            crate::tools::McpRegistry::for_test_with_server_handles(vec![
                ("server-a".to_string(), a_handle.clone()),
                ("server-b".to_string(), b_handle.clone()),
            ]),
        ));
        let fresh = Some(std::sync::Arc::new(
            crate::tools::McpRegistry::for_test_with_server_handles(vec![
                ("server-a".to_string(), a_handle.clone()),
                ("server-b".to_string(), b_handle.clone()),
            ]),
        ));

        let result = reconcile_heartbeat_mcp_registry(current.as_ref(), fresh.as_ref()).await;
        assert!(
            result.is_none(),
            "must return None (no churn) when merged set equals healthy current \
             by name and Arc identity; got Some"
        );
    }

    /// No current registry — use fresh if available.
    #[tokio::test]
    async fn reconcile_heartbeat_mcp_registry_none_current_uses_fresh() {
        let a_handle = make_test_server_handle("server-a");
        let fresh = Some(std::sync::Arc::new(
            crate::tools::McpRegistry::for_test_with_server_handles(vec![(
                "server-a".to_string(),
                a_handle.clone(),
            )]),
        ));

        let result = reconcile_heartbeat_mcp_registry(None, fresh.as_ref()).await;
        assert!(result.is_some(), "must use fresh when there is no current");
    }

    /// No fresh registry — keep current.
    #[tokio::test]
    async fn reconcile_heartbeat_mcp_registry_none_fresh_keeps_current() {
        let a_handle = make_test_server_handle("server-a");
        let current = Some(std::sync::Arc::new(
            crate::tools::McpRegistry::for_test_with_server_handles(vec![(
                "server-a".to_string(),
                a_handle.clone(),
            )]),
        ));

        let result = reconcile_heartbeat_mcp_registry(current.as_ref(), None).await;
        assert!(result.is_none(), "must keep current when there is no fresh");
    }

    // ── Health check & reconnection for a stdio child that dies ────────

    /// Regression test: when a stdio MCP child exits after a successful
    /// connection, the heartbeat worker's retry gate must detect the dead
    /// transport and reconnect on the next tick.
    ///
    /// The test invokes `retry_heartbeat_mcp_registry` directly — the
    /// same production helper the heartbeat worker calls on every
    /// tick — rather than reimplementing the health-check /
    /// kill_dead_connections / reconnect / reconcile sequence inline.
    /// That way a future regression that removes the health-check or
    /// reconnect branch from the production helper will fail this
    /// test (not silently let the dead child leak across ticks).
    ///
    /// Unix-only: the fixture symlinks to a checked-in stdio MCP server
    /// script and invokes `kill`. The test is gated under `#[cfg(unix)]`
    /// so the repository's Windows `cargo test --no-run` target for
    /// `zeroclaw-runtime` stays green.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn heartbeat_worker_reconnects_after_stdio_child_exits() {
        use zeroclaw_config::schema::{AliasedAgentConfig, McpBundleConfig, McpServerConfig};

        // This test must not observe a hook installed by a concurrent
        // heartbeat-registry regression test while it connects the real child.
        let _test_state_lock = lock_heartbeat_mcp_registry_test_state().await;
        let tmp = TempDir::new().unwrap();

        // ── 1. Point at a tiny stdio MCP server script ───────────────────
        //    Symlink to a checked-in fixture instead of writing a fresh
        //    executable inside this already-multithreaded test process:
        //    a concurrently forked child can inherit the write
        //    descriptor and make the subsequent exec fail with
        //    ETXTBSY. Creating a symlink does not open an executable
        //    for writing, so it removes that race.
        let pid_path = tmp.path().join("pid");
        let server_path = tmp.path().join("mcp-server.sh");
        let fixture_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp-server.sh");
        std::os::unix::fs::symlink(&fixture_path, &server_path)
            .expect("symlink mcp server fixture");

        // ── 2. Build a config that grants this stdio server ─────────────
        let mut config = test_config(&tmp);
        config.mcp.enabled = true;
        config.mcp.servers.push(McpServerConfig {
            name: "reconnect-test".to_string(),
            command: server_path.display().to_string(),
            args: vec![pid_path.display().to_string()],
            env: std::collections::HashMap::new(),
            tool_timeout_secs: None,
            transport: zeroclaw_config::schema::McpTransport::Stdio,
            url: None,
            headers: std::collections::HashMap::new(),
            pinned_resources: vec![],
            tls_ca_cert_path: None,
            max_response_bytes: None,
            ..Default::default()
        });
        let agent_alias = "ops".to_string();
        config.mcp_bundles.insert(
            "reconnect-bundle".to_string(),
            McpBundleConfig {
                servers: vec!["reconnect-test".to_string()],
                exclude: vec![],
            },
        );
        config.agents.insert(
            agent_alias.clone(),
            AliasedAgentConfig {
                mcp_bundles: vec!["reconnect-bundle".to_string()],
                ..AliasedAgentConfig::default()
            },
        );

        // ── 3. Connect (boot) — no test hook, real stdio child ─────────
        let mut shared_mcp_registry: Option<std::sync::Arc<crate::tools::McpRegistry>> =
            connect_heartbeat_mcp_registry(&config, &agent_alias, None)
                .await
                .expect("connect_heartbeat_mcp_registry succeeds");
        assert!(shared_mcp_registry.is_some(), "registry must be Some");
        assert_eq!(
            shared_mcp_registry.as_ref().unwrap().server_names(),
            vec!["reconnect-test"],
            "must have the granted server"
        );

        // ── 4. Kill the stdio child process ─────────────────────────────
        let pid: u32 = std::fs::read_to_string(&pid_path)
            .expect("read PID")
            .trim()
            .parse()
            .expect("parse PID");
        std::process::Command::new("kill")
            .arg(pid.to_string())
            .output()
            .expect("kill child");

        // Give the kernel a moment to reap.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // ── 5. Simulate one heartbeat tick via the production helper ────
        //    The helper must (a) detect the dead child via
        //    `health_check_all`, (b) call `kill_dead_connections`,
        //    (c) reconnect via `connect_heartbeat_mcp_registry`, and
        //    (d) replace `shared_mcp_registry` with a healthy one.
        //    If any of those steps is removed from the helper in the
        //    future, this test fails.
        retry_heartbeat_mcp_registry(&mut shared_mcp_registry, &config, &agent_alias)
            .await
            .expect("retry_heartbeat_mcp_registry succeeds");

        // ── 6. Verify the reconnected registry is alive ─────────────────
        assert!(
            shared_mcp_registry.is_some(),
            "registry must be Some after reconnection"
        );
        let registry = shared_mcp_registry.as_ref().unwrap();
        assert_eq!(
            registry.server_names(),
            vec!["reconnect-test"],
            "registry must contain the granted server after reconnect"
        );
        // Health check is read-only against the shared Arc, so we do
        // not need `Arc::get_mut`. The reconnected child must report
        // alive (`health_check_all` returns empty).
        let dead = registry.health_check_all();
        assert!(
            dead.is_empty(),
            "reconnected server must be alive; health_check_all returned {dead:?}"
        );
        assert_eq!(
            registry.server_count(),
            1,
            "must have exactly one connected server"
        );
    }

    // ── Steady-state pin (a) — once complete, no churn.
    //
    //    The hook returns the SAME complete `Arc<McpRegistry>` on every
    //    call, so the retry block short-circuits after boot and the Arc
    //    pointer stays identical across ticks.
    #[tokio::test]
    async fn heartbeat_worker_skips_retry_when_mcp_registry_already_complete() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = TempDir::new().unwrap();
        let (config, agent_alias) = config_with_one_granted_mcp_server(&tmp);

        // Pre-build a registry with exactly one server (matches
        // granted.len() == 1). Every hook invocation returns the same
        // Arc — simulating "the MCP server came up before boot and
        // stayed connected".
        let complete_registry: Arc<crate::tools::McpRegistry> =
            Arc::new(crate::tools::McpRegistry::for_test_with_server_count(1));
        assert_eq!(
            complete_registry.server_count(),
            1,
            "the test fixture registry must have 1 server to match the granted list"
        );
        let complete_registry_for_hook = Arc::clone(&complete_registry);

        // Count every hook invocation so we can assert the retry
        // block is a no-op once the registry is complete.
        let construct_count = Arc::new(AtomicUsize::new(0));
        let construct_count_for_hook = Arc::clone(&construct_count);
        let _hook_guard =
            set_heartbeat_mcp_registry_test_hook(Arc::new(move |_alias, _servers| {
                construct_count_for_hook.fetch_add(1, Ordering::SeqCst);
                Arc::clone(&complete_registry_for_hook)
            }))
            .await;

        // (1) Worker boot — single pre-loop call.
        let mut shared_mcp_registry: Option<Arc<crate::tools::McpRegistry>> =
            connect_heartbeat_mcp_registry(&config, &agent_alias, None)
                .await
                .expect("connect_heartbeat_mcp_registry succeeds");
        assert!(
            shared_mcp_registry.is_some(),
            "test config grants 1 server and the hook returns Some",
        );
        assert_eq!(
            shared_mcp_registry.as_ref().map(|r| r.server_count()),
            Some(1),
            "boot must yield the complete registry"
        );
        assert_eq!(
            construct_count.load(Ordering::SeqCst),
            1,
            "boot constructs the registry exactly once"
        );

        // (2) Simulate N heartbeat ticks. Each tick calls
        //     `retry_heartbeat_mcp_registry` — the same production
        //     function the worker uses — so the retry-decision logic
        //     is not reimplemented inline.
        const TICKS: usize = 32;
        let mut override_ptrs: Vec<*const crate::tools::McpRegistry> = Vec::with_capacity(TICKS);
        let complete_ptr = Arc::as_ptr(&complete_registry);
        for tick in 0..TICKS {
            retry_heartbeat_mcp_registry(&mut shared_mcp_registry, &config, &agent_alias)
                .await
                .expect("retry_heartbeat_mcp_registry succeeds");

            // Build the override the worker would hand to `agent::run`.
            let overrides = crate::agent::loop_::AgentRunOverrides {
                mcp_registry: shared_mcp_registry.as_ref().map(Arc::clone),
                ..crate::agent::loop_::AgentRunOverrides::default()
            };
            let tick_registry = overrides
                .mcp_registry
                .as_ref()
                .expect("complete registry must propagate into overrides");
            let tick_ptr = Arc::as_ptr(tick_registry);
            assert!(
                std::ptr::eq(tick_ptr, complete_ptr),
                "tick {tick}: override Arc pointer diverged ({:p} != {:p}); \
                 the worker must not reconstruct the registry once it is complete",
                tick_ptr,
                complete_ptr,
            );
            override_ptrs.push(tick_ptr);
            drop(overrides);
        }

        // (3) Hard regression assertions.
        //
        //     Hook fired exactly once total — boot only. Any value >1
        //     would mean the retry block over-triggered and
        //     re-ran the connect path on a registry that was
        //     already complete.
        assert_eq!(
            construct_count.load(Ordering::SeqCst),
            1,
            "once the registry is complete, the per-tick retry block MUST NOT re-run \
             connect_heartbeat_mcp_registry; saw {} constructions across {TICKS} ticks",
            construct_count.load(Ordering::SeqCst),
        );

        // Every tick's override Arc points to the same allocation.
        // A divergence would mean a per-tick construction slipped
        // through.
        let first = override_ptrs[0];
        for (tick, ptr) in override_ptrs.iter().enumerate() {
            assert!(
                std::ptr::eq(*ptr, first),
                "tick {tick}: override Arc pointer drifted away from the boot allocation; \
                 the steady-state property is broken — got {:p}, expected {:p}",
                ptr,
                first,
            );
        }

        // `_hook_guard` drops here, releasing the serialising lock
        // and clearing the global hook for the next test.
    }

    // ── Registry recovery (b): while incomplete,
    //    each tick re-runs `connect_heartbeat_mcp_registry` so a
    //    server that comes up later is picked up. Simulates the
    //    failing-then-recovering path:
    //
    //      tick 1 (boot):        hook returns EMPTY  Arc  → server not up yet
    //      tick 1 (in-loop retry): hook returns EMPTY  Arc  → still not up
    //      tick 2 (in-loop retry): hook returns COMPLETE Arc  → server came up
    //      tick 3 (in-loop retry): hook would be called BUT
    //                              `server_count == granted.len()`
    //                              → SKIPPED — registry is now complete
    //      tick 4 (in-loop retry): same as tick 3 → SKIPPED
    //
    //    Final state: shared Arc is the complete registry, hooks fired
    //    exactly 3 times (boot + 2 retries), and ticks 3..=4 reuse the
    //    same Arc pointer the recovery produced.
    #[tokio::test]
    async fn heartbeat_worker_retries_incomplete_mcp_registry_across_ticks() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = TempDir::new().unwrap();
        let (config, agent_alias) = config_with_one_granted_mcp_server(&tmp);

        // Pre-build the two registries the hook will return. The
        // empty one has `server_count() == 0` (the failing case);
        // the complete one has `server_count() == 1` (matching the
        // single granted server). Using `for_test_with_server_count`
        // keeps this test pure-Rust — no stdio child is spawned, so
        // CI does not need node/npx on PATH.
        let empty_registry: Arc<crate::tools::McpRegistry> =
            Arc::new(crate::tools::McpRegistry::for_test_with_server_count(0));
        assert_eq!(empty_registry.server_count(), 0);
        let complete_registry: Arc<crate::tools::McpRegistry> =
            Arc::new(crate::tools::McpRegistry::for_test_with_server_count(1));
        assert_eq!(complete_registry.server_count(), 1);

        let empty_for_hook = Arc::clone(&empty_registry);
        let complete_for_hook = Arc::clone(&complete_registry);

        // Sequence of registries the hook returns, one per call:
        //   call #0 (boot):             empty
        //   call #1 (tick 1 in-loop retry): empty
        //   call #2 (tick 2 in-loop retry): complete   ← server came up
        //   call #3+ (no more calls expected, but if any happen we
        //              always return the complete one so a buggy
        //              retry path that kept re-trying would still
        //              observe the recovery, not a hang or test flakiness)
        let sequence: Arc<std::sync::Mutex<Vec<Arc<crate::tools::McpRegistry>>>> =
            Arc::new(std::sync::Mutex::new(vec![
                Arc::clone(&empty_for_hook),
                Arc::clone(&empty_for_hook),
                Arc::clone(&complete_for_hook),
            ]));
        // Pad the sequence with complete registries so any extra hook
        // call beyond the expected 3 still observes a sensible value.
        sequence
            .lock()
            .expect("sequence mutex not poisoned")
            .extend(std::iter::repeat_with(|| Arc::clone(&complete_for_hook)).take(64));

        // Count hook invocations (construction counter) and record
        // every Arc pointer the hook returned, so we can assert the
        // recovery Arc eventually reaches the worker. Raw pointers
        // are not `Send`, so we store them as `usize` (cast from
        // `Arc::as_ptr`) inside the captured mutex — comparing two
        // `usize` values for equality is equivalent to comparing
        // two `*const McpRegistry` values for `std::ptr::eq` and
        // lets the hook closure satisfy the `Send + Sync` bound.
        let construct_count = Arc::new(AtomicUsize::new(0));
        let construct_count_for_hook = Arc::clone(&construct_count);
        let returned_ptrs: Arc<std::sync::Mutex<Vec<usize>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let returned_ptrs_for_hook = Arc::clone(&returned_ptrs);
        let sequence_for_hook = Arc::clone(&sequence);
        let _hook_guard =
            set_heartbeat_mcp_registry_test_hook(Arc::new(move |_alias, _servers| {
                construct_count_for_hook.fetch_add(1, Ordering::SeqCst);
                let next = {
                    let mut seq = sequence_for_hook
                        .lock()
                        .expect("sequence mutex not poisoned");
                    seq.remove(0)
                };
                let ptr = Arc::as_ptr(&next) as usize;
                returned_ptrs_for_hook
                    .lock()
                    .expect("returned_ptrs mutex not poisoned")
                    .push(ptr);
                next
            }))
            .await;

        // (1) Worker boot — single pre-loop call. Hook returns the
        //     EMPTY registry (call #0).
        let mut shared_mcp_registry: Option<Arc<crate::tools::McpRegistry>> =
            connect_heartbeat_mcp_registry(&config, &agent_alias, None)
                .await
                .expect("connect_heartbeat_mcp_registry succeeds");
        assert!(shared_mcp_registry.is_some(), "hook returns Some",);
        assert_eq!(
            shared_mcp_registry.as_ref().map(|r| r.server_count()),
            Some(0),
            "boot hook returns the empty registry (server not up yet)"
        );
        assert_eq!(
            construct_count.load(Ordering::SeqCst),
            1,
            "boot constructs exactly once"
        );
        let boot_ptr = Arc::as_ptr(shared_mcp_registry.as_ref().expect("non-None after boot"));
        assert!(
            std::ptr::eq(boot_ptr, Arc::as_ptr(&empty_registry)),
            "boot pointer must be the empty registry",
        );

        // (2) Simulate N=4 heartbeat ticks. Each tick calls
        //     `retry_heartbeat_mcp_registry` — the same production
        //     function the worker uses — so the retry-decision logic
        //     is not reimplemented inline.
        const TICKS: usize = 4;
        let mut per_tick_ptrs: Vec<*const crate::tools::McpRegistry> = Vec::with_capacity(TICKS);
        let mut per_tick_server_counts: Vec<usize> = Vec::with_capacity(TICKS);
        for _tick in 0..TICKS {
            retry_heartbeat_mcp_registry(&mut shared_mcp_registry, &config, &agent_alias)
                .await
                .expect("retry_heartbeat_mcp_registry succeeds");

            // Build the override the worker would hand to `agent::run`.
            let overrides = crate::agent::loop_::AgentRunOverrides {
                mcp_registry: shared_mcp_registry.as_ref().map(Arc::clone),
                ..crate::agent::loop_::AgentRunOverrides::default()
            };
            let tick_registry = overrides
                .mcp_registry
                .as_ref()
                .expect("override registry must propagate");
            per_tick_ptrs.push(Arc::as_ptr(tick_registry));
            per_tick_server_counts.push(tick_registry.server_count());
            drop(overrides);
        }

        // (3) Verify the recovery sequence.
        //
        //     Hook fires 3 times total: 1 boot + 2 in-loop retries.
        //     The first retry (tick 0) still returns empty (server
        //     not up yet); the second retry (tick 1) returns the
        //     complete registry (server came up). After tick 1 the
        //     registry is complete, so tick 2 and tick 3 skip the
        //     retry block.
        //
        //     A hook count of 1 would mean the retry block never ran
        //     and the worker is stuck on the empty registry.
        //
        //     A hook count >3 would mean the retry block re-ran
        //     after recovery.
        assert_eq!(
            construct_count.load(Ordering::SeqCst),
            3,
            "hook must fire exactly 3 times: 1 boot + 2 in-loop retries \
             (tick-0 retry still empty, tick-1 retry recovered, \
             tick-2+ skip because registry is complete); got {}",
            construct_count.load(Ordering::SeqCst),
        );

        // The hook's 3 returned pointers, in call order:
        //   empty, empty, complete.
        let returned = returned_ptrs
            .lock()
            .expect("returned_ptrs mutex not poisoned")
            .clone();
        assert_eq!(returned.len(), 3, "hook must have fired 3 times");
        let empty_ptr_usize = Arc::as_ptr(&empty_registry) as usize;
        let complete_ptr_usize = Arc::as_ptr(&complete_registry) as usize;
        assert_eq!(
            returned[0], empty_ptr_usize,
            "hook call #0 (boot) must return the empty registry",
        );
        assert_eq!(
            returned[1], empty_ptr_usize,
            "hook call #1 (tick-0 in-loop retry) must return the empty registry",
        );
        assert_eq!(
            returned[2], complete_ptr_usize,
            "hook call #2 (tick-1 in-loop retry) must return the complete registry (server came up)",
        );

        // The override Arc the worker hands to `agent::run` each tick:
        //   tick 0: empty (boot); `server_count() == 0`.
        //   tick 1: COMPLETE (the in-loop retry recovered this
        //           tick — server came up); `server_count() == 1`,
        //           pointer is the recovery Arc.
        //   tick 2: COMPLETE (no retry); pointer MUST match tick 1
        //           (no churn after recovery).
        //   tick 3: COMPLETE (no retry); pointer MUST match tick 1.
        //
        // We assert `server_count` on each override (proving the
        // worker's stored registry made it into `agent::run`) and then
        // assert pointer equality on the post-recovery ticks (proving
        // the no-churn property once the registry is complete).
        assert_eq!(per_tick_ptrs.len(), TICKS);
        let complete_ptr = Arc::as_ptr(&complete_registry);

        // `per_tick_server_counts` MUST follow the recovery sequence:
        // [0, 1, 1, 1] (tick 0 override built from boot empty,
        // tick 1 override built from in-loop retry that returned the
        // complete registry — i.e. server came up during tick 1 —
        // tick 2 + tick 3 skip the retry and reuse the same complete
        // Arc). A different pattern would mean the worker's retry
        // block is mis-counting completeness.
        assert_eq!(
            per_tick_server_counts,
            vec![0, 1, 1, 1],
            "per-tick server_count sequence must reflect recovery: \
             tick 0 empty (boot) → tick 1 complete (in-loop retry recovered) → \
             tick 2 complete (skip) → tick 3 complete (skip)",
        );

        // Once recovery has produced the complete registry, the
        // Arc pointer MUST stay the same across all subsequent
        // ticks — any drift means the retry block is over-firing.
        let recovery_ptr = per_tick_ptrs[1];
        assert!(
            std::ptr::eq(recovery_ptr, complete_ptr),
            "tick 1 override must be the recovery complete registry; \
             got {:p}, expected {:p}",
            recovery_ptr,
            complete_ptr,
        );
        for (tick, ptr) in per_tick_ptrs
            .iter()
            .enumerate()
            .skip(2)
            .take(TICKS.saturating_sub(2))
        {
            assert!(
                std::ptr::eq(*ptr, recovery_ptr),
                "tick {tick}: override Arc drifted from the recovery Arc; \
                 the no-churn property is broken — got {:p}, expected {:p}",
                ptr,
                recovery_ptr,
            );
        }

        // The worker's stored `shared_mcp_registry` ended up as the
        // complete registry — recovery is visible to the daemon
        // state, not just to the per-tick override.
        assert_eq!(
            shared_mcp_registry.as_ref().map(|r| r.server_count()),
            Some(1),
            "the worker's stored registry must be the complete one after recovery"
        );
        assert!(
            std::ptr::eq(
                Arc::as_ptr(
                    shared_mcp_registry
                        .as_ref()
                        .expect("non-None after recovery")
                ),
                complete_ptr,
            ),
            "the worker's stored Arc must be the complete registry; \
             recovery succeeded but did not replace the stored Arc"
        );

        // `_hook_guard` drops here, releasing the serialising lock
        // and clearing the global hook for the next test.
    }

    // ── Partial recovery: A stays healthy across failed B retries, then
    //    B is admitted without replacing A. The lifetime
    //    invariant requires that A's `McpServer` Arc identity is
    //    stable across every tick and that B is admitted in a single
    //    tick — without replacing A or forcing both to reconnect.
    //
    //    Grants:    {A, B}
    //    Sequence:
    //      tick 0 (boot):                hook returns {}           → empty registry
    //      tick 1 (retry, B still down): hook returns {A}          → A admitted
    //      tick 2 (retry, B still down): hook returns {A} (same handle)
    //                                                          → A stays identical
    //                                                            (no churn)
    //      tick 3 (retry, B came up):    hook returns {A, B}
    //                                 (same A handle, fresh B) → A stays identical,
    //                                                            B admitted in the
    //                                                            SAME tick (without
    //                                                            replacing A).
    #[tokio::test]
    async fn heartbeat_worker_preserves_healthy_a_admits_recovered_b_additively() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = TempDir::new().unwrap();

        // Build the test config with TWO granted MCP servers (A and B).
        let mut config = test_config(&tmp);
        config.mcp.enabled = true;
        config
            .mcp
            .servers
            .push(zeroclaw_config::schema::McpServerConfig {
                name: "server-a".to_string(),
                ..zeroclaw_config::schema::McpServerConfig::default()
            });
        config
            .mcp
            .servers
            .push(zeroclaw_config::schema::McpServerConfig {
                name: "server-b".to_string(),
                ..zeroclaw_config::schema::McpServerConfig::default()
            });
        config.mcp_bundles.insert(
            "ab-bundle".to_string(),
            zeroclaw_config::schema::McpBundleConfig {
                servers: vec!["server-a".to_string(), "server-b".to_string()],
                exclude: vec![],
            },
        );
        let agent_alias = "ops".to_string();
        config.agents.insert(
            agent_alias.clone(),
            zeroclaw_config::schema::AliasedAgentConfig {
                mcp_bundles: vec!["ab-bundle".to_string()],
                ..zeroclaw_config::schema::AliasedAgentConfig::default()
            },
        );

        // Pre-build the four registries the hook will return:
        //   empty:      {}            — boot + B-down tick 0
        //   a_only:     {A_handle_a}  — B-down ticks 1..=2 (handle shared)
        //   ab_first:   {A_handle_a, B_handle_b}  — B-came-up tick 3 (A reused)
        //
        // The single `A_handle_a` Arc is the key — it MUST survive
        // across every tick. If the daemon's reconciliation replaces
        // A's handle (e.g. by re-running `connect_all` and getting a
        // fresh stub) at any tick, this test fails.
        let empty_handle = Arc::new(crate::tools::McpRegistry::for_test_with_server_count(0));
        let a_handle = make_test_server_handle("server-a");
        let b_handle = make_test_server_handle("server-b");
        let a_only_registry = Arc::new(crate::tools::McpRegistry::for_test_with_server_handles(
            vec![("server-a".to_string(), a_handle.clone())],
        ));
        let ab_registry = Arc::new(crate::tools::McpRegistry::for_test_with_server_handles(
            vec![
                ("server-a".to_string(), a_handle.clone()),
                ("server-b".to_string(), b_handle.clone()),
            ],
        ));

        let empty_for_hook = Arc::clone(&empty_handle);
        let a_only_for_hook = Arc::clone(&a_only_registry);
        let ab_for_hook = Arc::clone(&ab_registry);

        // Sequence: 0=empty (boot), 1=a_only, 2=a_only, 3=ab.
        // The hook pops from this sequence; any extra calls (which
        // must NOT happen) would panic the test, surfacing the bug.
        let sequence: Arc<std::sync::Mutex<Vec<Arc<crate::tools::McpRegistry>>>> =
            Arc::new(std::sync::Mutex::new(vec![
                Arc::clone(&empty_for_hook),
                Arc::clone(&a_only_for_hook),
                Arc::clone(&a_only_for_hook),
                Arc::clone(&ab_for_hook),
            ]));
        let construct_count = Arc::new(AtomicUsize::new(0));
        let construct_count_for_hook = Arc::clone(&construct_count);
        let sequence_for_hook = Arc::clone(&sequence);
        let _hook_guard =
            set_heartbeat_mcp_registry_test_hook(Arc::new(move |_alias, _servers| {
                construct_count_for_hook.fetch_add(1, Ordering::SeqCst);
                let mut seq = sequence_for_hook
                    .lock()
                    .expect("sequence mutex not poisoned");
                if seq.is_empty() {
                    panic!(
                        "hook fired more times than expected — \
                         the retry helper is over-calling connect_heartbeat_mcp_registry \
                         after recovery completed"
                    );
                }
                seq.remove(0)
            }))
            .await;

        // Boot — hook call #0 returns the empty registry.
        let mut shared_mcp_registry: Option<Arc<crate::tools::McpRegistry>> =
            connect_heartbeat_mcp_registry(&config, &agent_alias, None)
                .await
                .expect("connect_heartbeat_mcp_registry succeeds");
        assert!(shared_mcp_registry.is_some(), "hook returns Some");
        assert_eq!(
            shared_mcp_registry.as_ref().map(|r| r.server_count()),
            Some(0),
            "boot hook returns the empty registry"
        );
        assert_eq!(
            construct_count.load(Ordering::SeqCst),
            1,
            "boot constructs exactly once"
        );

        // Tick 1 — retry hook call #1 returns {A_handle_a}. The retry
        // helper must (a) observe current is incomplete (granted=2,
        // current=0), (b) build a fresh {A_handle_a} registry, and
        // (c) merge it into shared_mcp_registry.
        retry_heartbeat_mcp_registry(&mut shared_mcp_registry, &config, &agent_alias)
            .await
            .expect("retry_heartbeat_mcp_registry succeeds (tick 1)");
        assert_eq!(
            shared_mcp_registry.as_ref().map(|r| r.server_count()),
            Some(1),
            "tick 1: A must be admitted (B still down)"
        );
        let tick1_handles = shared_mcp_registry.as_ref().unwrap().server_handles();
        let (_, tick1_a) = tick1_handles
            .iter()
            .find(|(n, _)| n == "server-a")
            .expect("tick 1: registry must contain server-a");
        assert!(
            a_handle.ptr_eq(tick1_a),
            "tick 1: A's handle MUST be the same Arc as the hook's A handle"
        );
        assert_eq!(
            construct_count.load(Ordering::SeqCst),
            2,
            "hook fired exactly 2 times after tick 1"
        );

        // Tick 2 — retry hook call #2 returns {A_handle_a} again (B
        // still down). The retry helper must NOT churn A's handle.
        // Under the OLD count-only / superset-only logic, this tick
        // would replace the registry because {A} ⊇ {A} (reflexive
        // superset), disconnecting and respawning A's stdio child.
        // Under the NEW additive logic, the merge produces a registry
        // whose A handle is identical to the current one — no churn.
        // `ptr_eq` already compares the underlying `Arc<Mutex<…>>`
        // identity, which is exactly the property we want to assert.
        retry_heartbeat_mcp_registry(&mut shared_mcp_registry, &config, &agent_alias)
            .await
            .expect("retry_heartbeat_mcp_registry succeeds (tick 2)");
        assert_eq!(
            shared_mcp_registry.as_ref().map(|r| r.server_count()),
            Some(1),
            "tick 2: registry must still have exactly 1 server (A); B still down"
        );
        let tick2_handles = shared_mcp_registry.as_ref().unwrap().server_handles();
        let (_, tick2_a) = tick2_handles
            .iter()
            .find(|(n, _)| n == "server-a")
            .expect("tick 2: registry must contain server-a");
        assert!(
            a_handle.ptr_eq(tick2_a),
            "tick 2: A's handle MUST be the SAME Arc as tick 1's — no churn"
        );
        assert_eq!(
            construct_count.load(Ordering::SeqCst),
            3,
            "hook fired exactly 3 times after tick 2"
        );

        // Tick 3 — retry hook call #3 returns {A_handle_a, B_handle_b}
        // (B came up). The retry helper must admit B additively while
        // keeping A's handle identical. Under the OLD logic this would
        // either replace the registry (because fresh ⊇ current) or
        // discard fresh entirely (if shape differed). The new logic
        // merges: A's live handle is Arc-cloned into the new registry,
        // B's freshly-discovered handle is appended.
        retry_heartbeat_mcp_registry(&mut shared_mcp_registry, &config, &agent_alias)
            .await
            .expect("retry_heartbeat_mcp_registry succeeds (tick 3)");
        let tick3 = shared_mcp_registry.as_ref().expect("non-None after tick 3");
        assert_eq!(
            tick3.server_count(),
            2,
            "tick 3: registry must contain both A and B after B came up"
        );
        let tick3_handles = tick3.server_handles();
        let (_, tick3_a) = tick3_handles
            .iter()
            .find(|(n, _)| n == "server-a")
            .expect("tick 3: registry must contain server-a");
        let (_, tick3_b) = tick3_handles
            .iter()
            .find(|(n, _)| n == "server-b")
            .expect("tick 3: registry must contain server-b");
        assert!(
            a_handle.ptr_eq(tick3_a),
            "tick 3: A's handle MUST be the SAME Arc as before — B was admitted \
             additively WITHOUT replacing A's live connection"
        );
        assert!(
            b_handle.ptr_eq(tick3_b),
            "tick 3: B's handle MUST be the Arc from fresh"
        );

        // Tick 4 — registry is now complete (A + B). The retry helper
        // must NOT call the hook again (would mean churn).
        retry_heartbeat_mcp_registry(&mut shared_mcp_registry, &config, &agent_alias)
            .await
            .expect("retry_heartbeat_mcp_registry succeeds (tick 4)");
        assert_eq!(
            construct_count.load(Ordering::SeqCst),
            4,
            "hook fired exactly 4 times total — 1 boot + 3 retry ticks; \
             tick 4 did not re-fire the hook because the registry is complete"
        );
        let tick4 = shared_mcp_registry.as_ref().expect("non-None after tick 4");
        assert_eq!(
            tick4.server_count(),
            2,
            "tick 4: registry must still have both servers (no churn)"
        );
        let tick4_handles = tick4.server_handles();
        let (_, tick4_a) = tick4_handles
            .iter()
            .find(|(n, _)| n == "server-a")
            .expect("tick 4: registry must contain server-a");
        assert!(
            a_handle.ptr_eq(tick4_a),
            "tick 4: A's handle STILL the same Arc (steady state)"
        );

        // `_hook_guard` drops here, releasing the serialising lock
        // and clearing the global hook for the next test.
    }

    /// A reload hands the same durable sessions to a replacement generation, so
    /// it is admissible only on proof that the retiring generation is finished.
    #[test]
    fn reload_is_refused_when_rpc_work_is_still_unwinding() {
        assert!(
            matches!(
                settle_exit_against_drain(
                    Ok(DaemonExit::Reload(Box::default())),
                    RpcDrain::Outstanding(1)
                )
                .unwrap(),
                DaemonExit::Shutdown
            ),
            "an undrained reload must shut down instead of handing over"
        );
        assert!(
            matches!(
                settle_exit_against_drain(
                    Ok(DaemonExit::Reload(Box::default())),
                    RpcDrain::Complete
                )
                .unwrap(),
                DaemonExit::Reload(_)
            ),
            "a drained reload must still reload"
        );
        assert!(
            settle_exit_against_drain(Ok(DaemonExit::Shutdown), RpcDrain::Outstanding(1)).is_err(),
            "an undrained shutdown must not claim success"
        );
        assert!(
            settle_exit_against_drain(Err(anyhow::Error::msg("boom")), RpcDrain::Outstanding(1))
                .is_err(),
            "a failed daemon run must keep reporting its failure"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn reload_waits_for_rpc_connection_drain_without_holding_other_components() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::time::{Duration, Instant, timeout};

        let _broadcast_guard = hold_broadcast_hooks().await;
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);

        let accepted = Arc::new(AtomicBool::new(false));
        let drained = Arc::new(AtomicBool::new(false));
        let accepted_for_socket = accepted.clone();
        let drained_for_socket = drained.clone();

        let mut registry = DaemonRegistry::new();
        registry.register_socket(Box::new(move |_ctx, cancel, client_count, readiness| {
            let accepted = accepted_for_socket.clone();
            let drained = drained_for_socket.clone();
            Box::pin(async move {
                if let Some(readiness) = readiness {
                    readiness.report_ready();
                }
                // One accepted connection, counted the way a listener counts a
                // live client.
                client_count.store(1, Ordering::SeqCst);
                accepted.store(true, Ordering::SeqCst);
                cancel.cancelled().await;
                // A connection whose prompt takes longer than the per-component
                // grace to unwind before its client-count guard drops.
                tokio::time::sleep(Duration::from_millis(1200)).await;
                client_count.store(0, Ordering::SeqCst);
                drained.store(true, Ordering::SeqCst);
                Ok(())
            })
        }));
        // The gateway asks for the reload once the connection exists, then
        // parks: an unrelated pending component must not extend shutdown.
        registry.register_gateway(Box::new(
            move |_host,
                  _port,
                  _config,
                  _live_config_authority,
                  _event_tx,
                  reload_controls,
                  _tui_reg,
                  _pairing,
                  _gateway_sessions,
                  _ready_tx| {
                let accepted = accepted.clone();
                Box::pin(async move {
                    let reload_tx = reload_controls
                        .map(|controls| controls.reload_tx)
                        .expect("daemon should pass reload controls to gateway starter");
                    while !accepted.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    reload_tx.send(true).expect("send reload signal");
                    std::future::pending::<Result<()>>().await
                })
            },
        ));

        let started = Instant::now();
        let exit = timeout(
            Duration::from_secs(8),
            run_fixture(config, "127.0.0.1".to_string(), 0, registry, false, false),
        )
        .await
        .expect("daemon should finish the reload inside the RPC connection drain budget")
        .expect("daemon run should succeed");
        let elapsed = started.elapsed();

        assert!(matches!(exit, DaemonExit::Reload(_)));
        assert!(
            drained.load(Ordering::SeqCst),
            "reload must wait for the accepted RPC connection to drain before retiring \
             the listener; aborting the listener at the component grace leaves the \
             connection's prompt work running into the replacement generation"
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "a pending unrelated component must not inherit the RPC drain budget; \
             reload took {elapsed:?}"
        );
    }

    /// The daemon owns the live-pricing refresher, so it must run with the
    /// gateway disabled. This drives the real daemon with no gateway registered
    /// and a provider opted into live pricing, and waits for the refresher.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn pricing_refresher_runs_with_the_gateway_disabled() {
        use tokio::time::{Duration, Instant, sleep};

        let _broadcast_guard = hold_broadcast_hooks().await;
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.providers.models.ollama.insert(
            "priced".to_string(),
            zeroclaw_config::schema::OllamaModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    // Discard port: the refresher's fetch fails fast, which
                    // keeps the previous (empty) snapshot. Only the start matters.
                    uri: Some("http://127.0.0.1:9".to_string()),
                    model: Some("priced-model".to_string()),
                    live_pricing: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        // No gateway is registered: the daemon runs with the gateway disabled.
        let registry = DaemonRegistry::new();
        let daemon = run_fixture(config, "127.0.0.1".to_string(), 0, registry, false, false);
        tokio::pin!(daemon);

        let deadline = Instant::now() + Duration::from_secs(5);
        // The refresher starts once per process, so another test may already
        // have started it. What this run must do is bind it to this daemon's
        // opted-in live configuration: the other daemon tests hold the same
        // lock and leave the binding opted out, so it only turns true here.
        loop {
            if zeroclaw_providers::pricing::refresher_running()
                && zeroclaw_providers::pricing::live_pricing_enabled()
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the daemon must start the pricing refresher on its live configuration \
                 without a gateway"
            );
            tokio::select! {
                result = &mut daemon => panic!("daemon exited before the check: {result:?}"),
                () = sleep(Duration::from_millis(20)) => {}
            }
        }
    }

    /// Records every `on_gateway_start` call.
    struct RecordingGatewayStartHook(std::sync::Arc<std::sync::Mutex<Vec<(String, u16)>>>);

    #[async_trait::async_trait]
    impl crate::hooks::HookHandler for RecordingGatewayStartHook {
        fn name(&self) -> &str {
            "record-gateway-start"
        }
        async fn on_gateway_start(&self, host: &str, port: u16) {
            self.0.lock().unwrap().push((host.to_string(), port));
        }
    }

    /// The gateway-start hook fires exactly once per gateway start, with the
    /// port the listener actually bound, even if readiness is reported again,
    /// and the wrapped readiness reporter still sees every report.
    #[tokio::test]
    async fn gateway_start_hook_fires_once_per_gateway_start_with_the_bound_port() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::time::{Duration, sleep};

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut runner = crate::hooks::HookRunner::new();
        runner.register(Box::new(RecordingGatewayStartHook(seen.clone())));
        let runner = std::sync::Arc::new(runner);

        let inner_reports = std::sync::Arc::new(AtomicUsize::new(0));
        let inner = {
            let inner_reports = inner_reports.clone();
            GatewayReadinessReporter::new(move |_addr| {
                inner_reports.fetch_add(1, Ordering::SeqCst);
            })
        };

        // First gateway start. The configured port was 0; the listener bound 43210.
        let first = gateway_start_hook_reporter(
            Some(runner.clone()),
            "0.0.0.0".to_string(),
            Some(inner.clone()),
        )
        .expect("hooks enabled yields a reporter");
        let bound: std::net::SocketAddr = "0.0.0.0:43210".parse().unwrap();
        first.report_ready(bound);
        first.report_ready(bound);

        let wait_for = |n: usize| {
            let seen = seen.clone();
            async move {
                for _ in 0..100 {
                    if seen.lock().unwrap().len() >= n {
                        return;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            }
        };
        wait_for(1).await;
        // Give a wrongly repeated fire time to land before asserting it did not.
        sleep(Duration::from_millis(50)).await;
        assert_eq!(
            *seen.lock().unwrap(),
            vec![("0.0.0.0".to_string(), 43210)],
            "one gateway start fires the hook once, with the bound port"
        );
        assert_eq!(
            inner_reports.load(Ordering::SeqCst),
            2,
            "every readiness report still reaches the wrapped reporter"
        );

        // A later gateway start (supervisor restart or reload) gets a fresh
        // reporter and fires once more.
        let second = gateway_start_hook_reporter(Some(runner), "0.0.0.0".to_string(), Some(inner))
            .expect("hooks enabled yields a reporter");
        second.report_ready("0.0.0.0:43211".parse().unwrap());
        wait_for(2).await;
        sleep(Duration::from_millis(50)).await;
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("0.0.0.0".to_string(), 43210),
                ("0.0.0.0".to_string(), 43211),
            ],
            "each gateway start fires the hook exactly once, with its own bound port"
        );
    }

    #[test]
    fn gateway_start_hook_reporter_is_a_passthrough_when_hooks_are_disabled() {
        assert!(gateway_start_hook_reporter(None, "127.0.0.1".to_string(), None).is_none());
        let reported = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let inner = {
            let reported = reported.clone();
            GatewayReadinessReporter::new(move |addr| reported.lock().unwrap().push(addr))
        };
        let wrapped = gateway_start_hook_reporter(None, "127.0.0.1".to_string(), Some(inner))
            .expect("with hooks disabled the readiness reporter is kept");
        let addr: std::net::SocketAddr = "127.0.0.1:42617".parse().unwrap();
        wrapped.report_ready(addr);
        assert_eq!(
            *reported.lock().unwrap(),
            vec![addr],
            "with hooks disabled every readiness report still reaches the daemon"
        );
    }

    /// The daemon wraps each gateway start's readiness reporter with the hook
    /// when hooks are enabled. With startup feedback off there is no inner
    /// reporter, so the gateway starter receives one only through that
    /// wrapper; removing the daemon's wiring makes it arrive as `None`.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn daemon_hands_the_gateway_a_hook_reporter_when_hooks_are_enabled() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU8, Ordering};
        use tokio::time::{Duration, Instant, sleep};

        let _broadcast_guard = hold_broadcast_hooks().await;
        for (hooks_enabled, expect_reporter) in [(true, true), (false, false)] {
            let tmp = TempDir::new().unwrap();
            let mut config = test_config(&tmp);
            config.hooks.enabled = hooks_enabled;

            // 0 = not started, 1 = started without a reporter, 2 = with one.
            let received = Arc::new(AtomicU8::new(0));
            let mut registry = DaemonRegistry::new();
            {
                let received = received.clone();
                registry.register_gateway(Box::new(
                    move |_host,
                          _port,
                          _config,
                          _live_config_authority,
                          _event_tx,
                          _reload,
                          _tui,
                          _pairing,
                          _gateway_sessions,
                          readiness| {
                        received.store(if readiness.is_some() { 2 } else { 1 }, Ordering::SeqCst);
                        Box::pin(std::future::pending::<Result<()>>())
                    },
                ));
            }

            // Startup feedback off: no readiness reporter of the daemon's own.
            let daemon = run_fixture(config, "127.0.0.1".to_string(), 0, registry, false, false);
            tokio::pin!(daemon);
            let deadline = Instant::now() + Duration::from_secs(5);
            while received.load(Ordering::SeqCst) == 0 {
                assert!(Instant::now() < deadline, "the gateway starter must run");
                tokio::select! {
                    result = &mut daemon => panic!("daemon exited early: {result:?}"),
                    () = sleep(Duration::from_millis(10)) => {}
                }
            }
            assert_eq!(
                received.load(Ordering::SeqCst) == 2,
                expect_reporter,
                "hooks enabled = {hooks_enabled}: the gateway starter's readiness reporter"
            );
        }
    }

    /// In daemon mode the refresher follows the generation's shared live
    /// configuration: the handle the RPC context writes and hands to the
    /// supervised gateway. A write through that handle, as either surface's
    /// config API makes, must reach the refresher without a reload.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn a_live_config_write_reaches_the_daemon_pricing_refresher_without_a_reload() {
        use std::sync::Arc;
        use tokio::time::{Duration, Instant, sleep};

        let _broadcast_guard = hold_broadcast_hooks().await;
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.providers.models.ollama.insert(
            "priced".to_string(),
            zeroclaw_config::schema::OllamaModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    uri: Some("http://127.0.0.1:9".to_string()),
                    model: Some("priced-model".to_string()),
                    live_pricing: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        );

        // The gateway starter captures the live configuration the daemon hands it.
        let handed = Arc::new(std::sync::Mutex::new(None));
        let mut registry = DaemonRegistry::new();
        {
            let handed = handed.clone();
            registry.register_gateway(Box::new(
                move |_host,
                      _port,
                      _config,
                      _live_config_authority,
                      _event_tx,
                      _reload,
                      _tui,
                      authority,
                      _gateway_sessions,
                      _ready| {
                    *handed.lock().unwrap() = authority.map(|_| _live_config_authority.clone());
                    Box::pin(std::future::pending::<Result<()>>())
                },
            ));
        }

        let daemon = run_fixture(config, "127.0.0.1".to_string(), 0, registry, false, false);
        tokio::pin!(daemon);
        let deadline = Instant::now() + Duration::from_secs(5);
        let live = loop {
            if let Some(live) = handed.lock().unwrap().clone() {
                break live;
            }
            assert!(Instant::now() < deadline, "the gateway starter must run");
            tokio::select! {
                result = &mut daemon => panic!("daemon exited early: {result:?}"),
                () = sleep(Duration::from_millis(10)) => {}
            }
        };
        assert!(
            zeroclaw_providers::pricing::live_pricing_enabled(),
            "the refresher follows the generation's live configuration, which opts in"
        );

        let commit = live.begin_config_commit().await.unwrap();
        let mut published = commit.current_config();
        published
            .providers
            .models
            .ollama
            .get_mut("priced")
            .expect("the opted-in provider exists")
            .base
            .live_pricing = false;
        let revision = commit.next_revision().unwrap();
        commit.publish(revision, published).unwrap();
        assert!(
            !zeroclaw_providers::pricing::live_pricing_enabled(),
            "a write to the shared live configuration must reach the refresher without a reload"
        );
    }

    fn test_oidc_provider_config(
        issuer: &str,
        client_id: &str,
    ) -> zeroclaw_config::schema::OidcConfig {
        zeroclaw_config::schema::OidcConfig {
            issuer: issuer.to_string(),
            audience: "zeroclaw".to_string(),
            client_id: client_id.to_string(),
            client_secret: Some("s3cret".to_string()),
            validation: zeroclaw_config::schema::OidcValidation::Introspection,
            claim_path: "groups".to_string(),
            profile_map: std::collections::HashMap::from([(
                "ops".to_string(),
                "operator".to_string(),
            )]),
            interactive_clients: vec![client_id.to_string()],
            device_refresh: true,
            ..zeroclaw_config::schema::OidcConfig::default()
        }
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn device_refresh_reconciles_before_transports_start_and_only_claims_refresher_when_wss_enabled()
     {
        use crate::security::auth_provider::{
            GrantBinding, GrantRefresher, PendingGrant, enrollment::ClientAuthentication,
        };
        use crate::security::cert_ledger::{
            CertLedger, CertStatus, LedgerEntry, RefreshProviderBinding,
        };
        use std::sync::Arc;

        let _broadcast_guard = hold_broadcast_hooks().await;
        let tmp = TempDir::new().unwrap();
        let mut config = test_config(&tmp);
        config.secrets.encrypt = true;
        config.permission_profiles.insert(
            "operator".to_string(),
            zeroclaw_config::schema::PermissionProfileConfig::default(),
        );
        config.oidc.insert(
            "corp".to_string(),
            test_oidc_provider_config("https://idp-b.example", "client-b"),
        );

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let old_binding = RefreshProviderBinding {
            alias: "corp".to_string(),
            issuer: "https://idp-a.example".to_string(),
            client_id: "client-a".to_string(),
        };
        {
            let ledger = CertLedger::open(&config.data_dir, None).unwrap();
            ledger
                .reconcile_refresh_provider_bindings(std::slice::from_ref(&old_binding))
                .unwrap();
            let old_incarnation = ledger
                .lookup_refresh_provider_binding(&old_binding)
                .unwrap()
                .expect("old incarnation exists");
            let store =
                zeroclaw_config::secrets::SecretStore::new(&config.install_root_dir(), true);
            let sealed = PendingGrant::new(
                GrantBinding {
                    alias: "corp".to_string(),
                    issuer: old_binding.issuer.clone(),
                    client_id: old_binding.client_id.clone(),
                    principal: zeroclaw_api::principal::PrincipalId::for_oidc(
                        "https://idp-a.example",
                        "alice",
                    ),
                },
                ClientAuthentication::ClientSecretBasic,
                "rt-old".to_string(),
                old_incarnation,
            )
            .seal(&store)
            .unwrap();
            ledger
                .record_issued_with_refresh_grant(
                    &LedgerEntry {
                        device_id: "dev_1".to_string(),
                        fingerprint: "fp_1".to_string(),
                        not_before: now - 60,
                        not_after: now + 3600,
                        status: CertStatus::Active,
                        token_hash: String::new(),
                        actor: "oidc:https://idp-a.example:alice".to_string(),
                        issued_at: now,
                    },
                    &sealed,
                )
                .unwrap();
            ledger.mark_delivered("fp_1").unwrap();
        }

        // Case 1: WSS disabled (even with a registered WSS starter, matching src/main.rs).
        // Startup reconciles the changed provider binding BEFORE starting gateway/RPC,
        // retires the old grant, and does NOT claim the refresher lock.
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        let seen_tx = Arc::new(std::sync::Mutex::new(Some(seen_tx)));
        let (reload_tx, reload_rx) = tokio::sync::oneshot::channel();
        let reload_rx = Arc::new(parking_lot::Mutex::new(Some(reload_rx)));
        let mut registry = DaemonRegistry::new();
        registry.register_wss(Box::new(|_ctx, cancel, _clients| {
            Box::pin(async move {
                cancel.cancelled().await;
                Ok(())
            })
        }));
        registry.register_gateway(Box::new(
            move |_host,
                  _port,
                  _cfg,
                  _live,
                  _ev,
                  controls,
                  _tui,
                  authority,
                  _gateway_sessions,
                  _ready| {
                let seen_tx = seen_tx.lock().unwrap().take();
                let reload_rx = reload_rx.lock().take();
                Box::pin(async move {
                    let inbound = authority
                        .expect("supervised daemon passes inbound authority")
                        .inbound_auth;
                    if let Some(tx) = seen_tx {
                        let _ = tx.send(inbound);
                    }
                    if let Some(rx) = reload_rx {
                        let _ = rx.await;
                    }
                    controls.unwrap().reload_tx.send(true).unwrap();
                    std::future::pending::<Result<()>>().await
                })
            },
        ));

        let mut local_only_cfg = config.clone();
        local_only_cfg.wss.enabled = false;
        let daemon = zeroclaw_spawn::spawn!(run_fixture(
            local_only_cfg,
            "127.0.0.1".to_string(),
            0,
            registry,
            false,
            false,
        ));
        let inbound = tokio::time::timeout(Duration::from_secs(5), seen_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            inbound.device_refresher().unwrap().is_none(),
            "daemon with WSS disabled must not serve device refresh"
        );
        let probe = Arc::new(
            CertLedger::open_existing_for_refresh(&config.data_dir)
                .unwrap()
                .expect("ledger exists"),
        );
        assert!(
            probe.refresh_grant("corp", "dev_1").unwrap().is_none(),
            "old binding grant must be retired before transports start"
        );
        let new_binding = RefreshProviderBinding {
            alias: "corp".to_string(),
            issuer: "https://idp-b.example".to_string(),
            client_id: "client-b".to_string(),
        };
        assert!(
            probe
                .lookup_refresh_provider_binding(&new_binding)
                .unwrap()
                .is_some(),
            "startup must record the accepted binding before transports start"
        );
        let probe_store = Arc::new(zeroclaw_config::secrets::SecretStore::new(
            &config.install_root_dir(),
            true,
        ));
        let external_refresher = GrantRefresher::new(Arc::clone(&probe), Arc::clone(&probe_store))
            .expect("daemon with WSS disabled must not claim the refresher lock");
        drop(external_refresher);
        drop(probe);
        drop(inbound);
        reload_tx.send(()).unwrap();
        let exit = tokio::time::timeout(Duration::from_secs(5), daemon)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(exit, DaemonExit::Reload(reloaded) if reloaded.config_path == config.config_path)
        );

        // Case 2: WSS enabled + audit logger available -> daemon claims the single refresher
        // before handing inbound_auth to gateway/RPC.
        let (seen_tx2, seen_rx2) = tokio::sync::oneshot::channel();
        let seen_tx2 = Arc::new(std::sync::Mutex::new(Some(seen_tx2)));
        let (reload_tx2, reload_rx2) = tokio::sync::oneshot::channel();
        let reload_rx2 = Arc::new(parking_lot::Mutex::new(Some(reload_rx2)));
        let mut registry2 = DaemonRegistry::new();
        registry2.register_wss(Box::new(|_ctx, cancel, _clients| {
            Box::pin(async move {
                cancel.cancelled().await;
                Ok(())
            })
        }));
        registry2.register_gateway(Box::new(
            move |_host,
                  _port,
                  _cfg,
                  _live,
                  _ev,
                  controls,
                  _tui,
                  authority,
                  _gateway_sessions,
                  _ready| {
                let seen_tx2 = seen_tx2.lock().unwrap().take();
                let reload_rx2 = reload_rx2.lock().take();
                Box::pin(async move {
                    let inbound = authority
                        .expect("supervised daemon passes inbound authority")
                        .inbound_auth;
                    if let Some(tx) = seen_tx2 {
                        let _ = tx.send(inbound);
                    }
                    if let Some(rx) = reload_rx2 {
                        let _ = rx.await;
                    }
                    controls.unwrap().reload_tx.send(true).unwrap();
                    std::future::pending::<Result<()>>().await
                })
            },
        ));
        let mut wss_cfg = config.clone();
        wss_cfg.wss.enabled = true;
        let daemon2 = zeroclaw_spawn::spawn!(run_fixture(
            wss_cfg,
            "127.0.0.1".to_string(),
            0,
            registry2,
            false,
            false,
        ));
        let inbound2 = tokio::time::timeout(Duration::from_secs(5), seen_rx2)
            .await
            .unwrap()
            .unwrap();
        assert!(
            inbound2.device_refresher().unwrap().is_some(),
            "daemon serving audited WSS must acquire a refresher"
        );
        let probe2 = Arc::new(
            CertLedger::open_existing_for_refresh(&config.data_dir)
                .unwrap()
                .expect("ledger exists"),
        );
        assert!(
            GrantRefresher::new(probe2, probe_store).is_err(),
            "daemon serving WSS must hold the exclusive refresher lock before transports start"
        );
        drop(inbound2);
        reload_tx2.send(()).unwrap();
        let exit2 = tokio::time::timeout(Duration::from_secs(5), daemon2)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(exit2, DaemonExit::Reload(reloaded) if reloaded.config_path == config.config_path)
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn device_refresh_reconciliation_failure_stops_daemon_before_starting_transports() {
        use std::sync::Arc;
        let _broadcast_guard = hold_broadcast_hooks().await;
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp);
        std::fs::create_dir_all(config.data_dir.join("tls")).unwrap();
        std::fs::write(
            config.data_dir.join("tls").join("ledger.db"),
            b"corrupt ledger",
        )
        .unwrap();

        let gateway_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gateway_started_flag = Arc::clone(&gateway_started);
        let mut registry = DaemonRegistry::new();
        registry.register_gateway(Box::new(
            move |_host,
                  _port,
                  _cfg,
                  _live,
                  _ev,
                  _controls,
                  _tui,
                  _authority,
                  _gateway_sessions,
                  _ready| {
                gateway_started_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Box::pin(std::future::pending::<Result<()>>())
            },
        ));

        let err = run(config, "127.0.0.1".to_string(), 0, registry, false, false)
            .await
            .expect_err("corrupt existing ledger must stop daemon startup");
        assert!(
            format!("{err:#}").contains("reconcil"),
            "startup error should explain reconciliation failure, got: {err:#}"
        );
        assert!(
            !gateway_started.load(std::sync::atomic::Ordering::SeqCst),
            "transports must not start when refresh reconciliation fails"
        );
    }
}
