//! Shared context threaded from `daemon::run()` through the Unix socket
//! listener into each per-connection [`super::dispatch::RpcDispatcher`].

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;
use tokio::sync::oneshot;

use zeroclaw_api::channel::{ApprovalReplyResult, ChannelApprovalResponse};
use zeroclaw_config::cost::tracker::CostTracker;
use zeroclaw_config::live::LiveConfigHandle;
use zeroclaw_config::schema::Config;
use zeroclaw_infra::session_repository::SessionRepository;

use super::session::SessionStore;
use super::tui_identity::TuiRegistry;
use crate::LiveConfigAuthority;
use crate::daemon::ChannelGenerationControl;
use crate::live_config_authority::{ConfigCommit, ConfigCommitError};

#[derive(Default)]
pub struct ApprovalPendingMap {
    /// `request_id -> (originating session_id, responder)`. The session ID
    /// binds each in-flight approval to the session it was raised for, so
    /// `session/approve` authorizes against that session's owner instead
    /// of trusting a client-supplied `session_id` or the bare
    /// `request_id`.
    inner: std::sync::Mutex<HashMap<String, PendingApprovalEntry>>,
}

struct PendingApprovalEntry {
    registration: Arc<ApprovalRegistration>,
    tx: oneshot::Sender<ApprovalReplyResult>,
}

/// The pending entry owns routing and the prepared approval's audit capability.
/// Retained references identify this registration across authorization awaits.
pub struct ApprovalRegistration {
    session_id: String,
    audit: Option<Arc<dyn zeroclaw_api::session_events::capture::PreparedToolPort>>,
    allow_always: AtomicBool,
}

impl ApprovalRegistration {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn set_allow_always(&self, allowed: bool) {
        self.allow_always.store(allowed, Ordering::Release);
    }

    pub fn allows_always(&self) -> bool {
        self.allow_always.load(Ordering::Acquire)
    }

    pub async fn record_reply(
        &self,
        actor: zeroclaw_api::session_events::EventActor,
        response: ChannelApprovalResponse,
        evidence: Value,
    ) -> anyhow::Result<Option<zeroclaw_api::session_events::EventId>> {
        if let Some(audit) = &self.audit {
            return audit
                .record_approval_reply(actor, response, evidence)
                .await
                .map(Some);
        }
        Ok(None)
    }

    pub async fn record_rejection(
        &self,
        classification: &str,
        evidence: Value,
    ) -> anyhow::Result<()> {
        if let Some(audit) = &self.audit {
            audit
                .record_approval_reply_rejected(classification.into(), evidence)
                .await?;
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ApprovalResolution {
    Resolved,
    StaleRegistration,
    WrongSession,
    ReceiverClosed,
}

pub struct PendingApproval {
    map: Arc<ApprovalPendingMap>,
    request_id: String,
    registration: Arc<ApprovalRegistration>,
    active: bool,
}

impl PendingApproval {
    pub fn disarm(&mut self) {
        self.active = false;
    }

    pub fn set_allow_always(&self, allowed: bool) {
        self.registration.set_allow_always(allowed);
    }
}

impl Drop for PendingApproval {
    fn drop(&mut self) {
        if self.active {
            self.map
                .remove_registered(&self.request_id, &self.registration);
        }
    }
}

impl ApprovalPendingMap {
    pub fn register(
        self: &Arc<Self>,
        request_id: String,
        session_id: String,
        tx: oneshot::Sender<ApprovalReplyResult>,
    ) -> PendingApproval {
        let registration = self.insert(request_id.clone(), session_id, tx);
        PendingApproval {
            map: Arc::clone(self),
            request_id,
            registration,
            active: true,
        }
    }

    pub fn insert(
        &self,
        request_id: String,
        session_id: String,
        tx: oneshot::Sender<ApprovalReplyResult>,
    ) -> Arc<ApprovalRegistration> {
        let registration = Arc::new(ApprovalRegistration {
            session_id,
            audit: zeroclaw_api::session_events::capture::current_tool_preparation(),
            allow_always: AtomicBool::new(true),
        });
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).insert(
            request_id,
            PendingApprovalEntry {
                registration: registration.clone(),
                tx,
            },
        );
        registration
    }

    #[cfg(test)]
    pub fn resolve(
        &self,
        request_id: &str,
        session_id: &str,
        response: ApprovalReplyResult,
    ) -> bool {
        let Some(registration) = self.registration_for(request_id) else {
            return false;
        };
        self.take_registered(request_id, session_id, &registration)
            .is_ok_and(|tx| tx.send(response).is_ok())
    }

    /// Consume only the registration that was authorized before the wait.
    /// Its sender stays local while the reply is durably observed.
    pub fn take_registered(
        &self,
        request_id: &str,
        session_id: &str,
        registration: &Arc<ApprovalRegistration>,
    ) -> Result<oneshot::Sender<ApprovalReplyResult>, ApprovalResolution> {
        let mut pending = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if pending
            .get(request_id)
            .is_none_or(|entry| !Arc::ptr_eq(&entry.registration, registration))
        {
            return Err(ApprovalResolution::StaleRegistration);
        }
        if registration.session_id != session_id {
            return Err(ApprovalResolution::WrongSession);
        }
        if let Some(entry) = pending.remove(request_id) {
            return Ok(entry.tx);
        }
        Err(ApprovalResolution::StaleRegistration)
    }

    pub fn registration_for(&self, request_id: &str) -> Option<Arc<ApprovalRegistration>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(request_id)
            .map(|entry| Arc::clone(&entry.registration))
    }

    /// The session id an in-flight approval was raised for, if still
    /// pending. `session/approve` authorizes the caller against this
    /// session's owner, never against client-supplied routing.
    #[cfg(test)]
    pub fn session_for(&self, request_id: &str) -> Option<String> {
        self.registration_for(request_id)
            .map(|registration| registration.session_id.clone())
    }

    fn remove_registered(&self, request_id: &str, registration: &Arc<ApprovalRegistration>) {
        let mut pending = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if pending
            .get(request_id)
            .is_some_and(|entry| Arc::ptr_eq(&entry.registration, registration))
        {
            pending.remove(request_id);
        }
    }

    #[cfg(test)]
    pub fn remove(&self, request_id: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(request_id)
            .is_some()
    }

    /// Whether any approval raised for `session_id` is still waiting for an
    /// answer.
    pub fn has_pending_for_session(&self, session_id: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|entry| entry.registration.session_id == session_id)
    }

    #[cfg(test)]
    pub fn contains(&self, request_id: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(request_id)
    }
}

/// Daemon-wide state shared across all RPC connections.
pub struct RpcContext {
    /// Standalone contexts without a host inventory cannot offer channels.
    pub(crate) channel_available: crate::quickstart::ChannelAvailable,
    /// Gateway lifecycle authority shared by this daemon generation. `None`
    /// means this context runs without a supervised gateway.
    pub gateway_sessions: Option<zeroclaw_infra::gateway_session::GatewaySessionCoordination>,
    /// Read-only live config handle: RPC readers observe the published
    /// config and its revision as one pair and cannot bypass publication
    /// with a raw write. Mutating handlers admit through
    /// `RpcContext::begin_config_commit` instead.
    pub config: LiveConfigHandle,

    /// The live-config authority that owns this context's publication
    /// transaction: the process-wide writer mutex, the parent config-write
    /// lifecycle lease, and the published pair. Every RPC config writer
    /// serializes through it before cloning the current config, and the
    /// irreversible save-and-publish phase of each commit runs retained
    /// (see `save_and_publish_config` in `dispatch.rs`), so request
    /// cancellation cannot abandon a dispatched commit.
    pub config_authority: LiveConfigAuthority,

    /// Alias-scoped admission and destructive lifecycle authority paired with
    /// this context's live config identity.
    pub agent_lifecycle: crate::live_config_authority::AgentLifecycleCoordinator,

    /// Current daemon channel generation. Present only for daemon-owned RPC
    /// contexts; standalone/test contexts cannot retire a live channel set.
    pub(crate) channel_generation_control: Option<Arc<ChannelGenerationControl>>,

    /// In-memory session store for active RPC sessions.
    pub sessions: Arc<SessionStore>,

    /// Injected application composition; this transport cannot construct a
    /// session writer or select an independent backend.
    pub native_sessions: Option<Arc<dyn zeroclaw_kernel::session::engine::EngineSessionSource>>,

    /// Memory subsystem (`dyn Memory` from `zeroclaw-api`).
    pub memory: Option<Arc<dyn zeroclaw_api::memory_traits::Memory>>,

    /// Cost tracking. `None` when cost tracking is disabled.
    pub cost_tracker: Option<Arc<CostTracker>>,

    /// Daemon-wide event broadcast. RPC handlers subscribe to forward
    /// events as JSON-RPC notifications (`logs/subscribe`).
    pub event_tx: Option<tokio::sync::broadcast::Sender<Value>>,

    /// Recent observer frames on the same bus (`events/history`). `None`
    /// when there is no daemon event bus.
    pub event_history: Option<Arc<crate::observability::EventBuffer>>,

    /// Replayable, bounded subscription sources (`logs/subscribe`,
    /// `events/subscribe`). The daemon feeds it from its event bus.
    pub subscriptions: Arc<crate::rpc::subscription::SubscriptionHub>,

    /// Write `true` to trigger a daemon-level config reload. Mirrors
    /// the gateway's `/admin/reload` mechanism.
    pub reload_tx: Option<tokio::sync::watch::Sender<bool>>,

    /// Write `true` to ask the current gateway listener to shut down before
    /// daemon reload rebinds the same address.
    pub gateway_shutdown_tx: Option<tokio::sync::watch::Sender<bool>>,

    /// In-flight approval requests waiting for session/approve RPC calls.
    pub approval_pending: Arc<ApprovalPendingMap>,

    /// Live TUI client registry. Tracks connected TUI sessions by UID.
    /// **Source of truth** for "which TUIs are connected right now."
    pub tui_registry: Arc<TuiRegistry>,

    /// Metadata view over the standard session catalog, shared by entrances.
    /// `None` when unavailable; required metadata operations fail closed.
    pub session_repository: Option<Arc<SessionRepository>>,

    /// Shared SOP engine from the daemon (for RPC/TUI agent sessions).
    /// `None` when standalone — sessions build their own.
    pub sop_engine: Option<Arc<std::sync::Mutex<crate::sop::SopEngine>>>,
    /// The daemon generation's driver supervisor set. Approval surfaces
    /// register resumed headless drivers here so reload drains them instead
    /// of letting them run detached under superseded configuration.
    pub sop_driver_handles: Option<crate::sop::SopDriverHandles>,
    pub sop_audit: Option<Arc<crate::sop::SopAuditLogger>>,

    /// Lifecycle hook runner. `None` when hooks are disabled in config.
    pub hooks: Option<Arc<crate::hooks::HookRunner>>,

    /// The daemon's single certificate audit logger — the ONE writer of the
    /// Merkle-chained audit file, shared by enrollment, in-band renewal and
    /// the issued-cert ledger.
    ///
    /// This field is the source of truth for "which logger owns the audit
    /// file". `AuditLogger` serializes writers with a mutex held inside the
    /// instance, so a per-request logger only appears safe: two instances
    /// recover the same chain tip and both claim it, and `verify_chain` then
    /// rejects a file every individual write was correct against. Certificate
    /// paths must clone this `Arc`, never call `AuditLogger::new`.
    ///
    /// `None` only when the logger could not be constructed (for example
    /// `sign_events = true` with no usable `ZEROCLAW_AUDIT_SIGNING_KEY`).
    /// Certificate paths fail closed on `None` rather than issuing
    /// credentials with no trail.
    pub cert_audit: Option<Arc<crate::security::audit::AuditLogger>>,
    /// Inbound authentication layer: providers, shared resolver, and the
    /// live pairing/roster authorities. Always present — a default config
    /// yields the legacy local shared-operator behavior, never a bypass.
    pub auth: Arc<crate::rpc::auth::RpcInboundAuth>,

    /// Test-only pause between the prepare and commit halves of
    /// `commit_config_with_live_session_refresh`. See `ConfigCommitPause`.
    #[cfg(test)]
    pub config_commit_pause: Option<Arc<ConfigCommitPause>>,
}

/// Test-only pause point inside `commit_config_with_live_session_refresh`:
/// fires `arrived` once the prepare phase has completed (so every per-session
/// skip decision has already dropped the skipped sessions' ordering guards
/// and the `list_ids()` snapshot has passed), then parks on `release` until
/// the test fires it. Lets a regression drive other RPCs (`session/configure`,
/// session rehydration) deterministically inside the prepared-and-skipped
/// window — after the refresh snapshot has passed over a session but before
/// the candidate config is saved and swapped.
#[cfg(test)]
#[derive(Default)]
pub struct ConfigCommitPause {
    /// Notified (once) when the commit reaches the pause.
    pub arrived: tokio::sync::Notify,
    /// The commit parks on this after `arrived`; the test releases it.
    pub release: tokio::sync::Notify,
}

impl RpcContext {
    /// Admit one serialized config write on this context's authority.
    /// Fails closed once the daemon generation is closing.
    pub(crate) async fn begin_config_commit(&self) -> Result<ConfigCommit, ConfigCommitError> {
        self.config_authority.begin_config_commit().await
    }

    /// Build a minimal context sharing `authority`'s publication domain —
    /// the cross-surface shape the daemon wires and the mixed
    /// HTTP/RPC writer tests exercise.
    #[cfg(any(test, feature = "test-util"))]
    pub fn for_authority(
        authority: &LiveConfigAuthority,
        sessions: Arc<SessionStore>,
    ) -> Arc<Self> {
        let auth = crate::rpc::auth::RpcInboundAuth::for_tests(&authority.live_handle().read());
        Arc::new(Self {
            config: authority.live_handle(),
            config_authority: authority.clone(),
            agent_lifecycle: authority.agent_lifecycle(),
            channel_generation_control: None,
            channel_available: |_| false,
            gateway_sessions: None,
            sessions,
            // Persistence fixtures exercise the same durable session path as
            // the daemon.  Keeping the repository without its engine source
            // makes owner resolution fail before the actual authorization
            // assertion is reached.
            native_sessions: Some(Arc::new(zeroclaw_session_host::NativeSessionHub::new(
                authority.live_handle(),
            ))),
            memory: None,
            cost_tracker: None,
            event_tx: None,
            event_history: None,
            subscriptions: Arc::new(crate::rpc::subscription::SubscriptionHub::new()),
            reload_tx: None,
            gateway_shutdown_tx: None,
            approval_pending: Arc::new(ApprovalPendingMap::default()),
            tui_registry: Arc::new(TuiRegistry::new_unsigned()),
            session_repository: None,
            sop_engine: None,
            sop_driver_handles: None,
            sop_audit: None,
            hooks: None,
            cert_audit: None,
            auth,
            #[cfg(test)]
            config_commit_pause: None,
        })
    }

    pub fn for_live_test(config: Config, sessions: Arc<SessionStore>) -> Arc<Self> {
        // Same resolver as the daemon, so this harness signs as production does.
        let tui_registry = Arc::new(TuiRegistry::for_config(&config));
        let data_dir = config.data_dir.clone();
        // Mirrors the daemon: one shared certificate audit logger for the
        // whole context, best-effort like the ACP store above.
        let cert_audit = crate::security::audit::AuditLogger::open_shared(
            config.security.audit.clone(),
            data_dir.clone(),
        )
        .ok();
        let session_repository = SessionRepository::new(&data_dir).ok().map(Arc::new);
        let auth = crate::rpc::auth::RpcInboundAuth::for_tests(&config);
        let authority = LiveConfigAuthority::new(config);
        Arc::new(Self {
            config: authority.live_handle(),
            config_authority: authority.clone(),
            agent_lifecycle: authority.agent_lifecycle(),
            channel_generation_control: None,
            channel_available: |_| false,
            gateway_sessions: None,
            sessions,
            native_sessions: None,
            memory: None,
            cost_tracker: None,
            event_tx: None,
            event_history: None,
            subscriptions: Arc::new(crate::rpc::subscription::SubscriptionHub::new()),
            reload_tx: None,
            gateway_shutdown_tx: None,
            approval_pending: Arc::new(ApprovalPendingMap::default()),
            tui_registry,
            session_repository,
            sop_engine: None,
            sop_driver_handles: None,
            sop_audit: None,
            hooks: None,
            #[cfg(test)]
            config_commit_pause: None,
            cert_audit,
            auth,
        })
    }

    #[cfg(test)]
    pub fn minimal(config: Config, sessions: Arc<SessionStore>) -> Arc<Self> {
        let auth = crate::rpc::auth::RpcInboundAuth::for_tests(&config);
        let authority = LiveConfigAuthority::for_tests(config);
        Arc::new(Self {
            config: authority.live_handle(),
            config_authority: authority.clone(),
            agent_lifecycle: authority.agent_lifecycle(),
            channel_generation_control: None,
            channel_available: |_| false,
            gateway_sessions: None,
            sessions,
            native_sessions: None,
            memory: None,
            cost_tracker: None,
            event_tx: None,
            event_history: None,
            subscriptions: Arc::new(crate::rpc::subscription::SubscriptionHub::new()),
            reload_tx: None,
            gateway_shutdown_tx: None,
            approval_pending: Arc::new(ApprovalPendingMap::default()),
            tui_registry: Arc::new(TuiRegistry::new_unsigned()),
            session_repository: None,
            sop_engine: None,
            sop_driver_handles: None,
            sop_audit: None,
            hooks: None,
            #[cfg(test)]
            config_commit_pause: None,
            cert_audit: None,
            auth,
        })
    }

    /// Like [`RpcContext::minimal`] but with the shared certificate audit
    /// logger the daemon wires in production. Certificate-path tests must use
    /// this: `minimal` leaves `cert_audit` unset, and those handlers fail
    /// closed without it.
    #[cfg(test)]
    pub fn minimal_with_cert_audit(config: Config, sessions: Arc<SessionStore>) -> Arc<Self> {
        let cert_audit = crate::security::audit::AuditLogger::open_shared(
            config.security.audit.clone(),
            config.data_dir.clone(),
        )
        .ok();
        let auth = crate::rpc::auth::RpcInboundAuth::for_tests(&config);
        let authority = LiveConfigAuthority::for_tests(config);
        Arc::new(Self {
            config: authority.live_handle(),
            config_authority: authority.clone(),
            agent_lifecycle: authority.agent_lifecycle(),
            channel_generation_control: None,
            channel_available: |_| false,
            gateway_sessions: None,
            sessions,
            native_sessions: None,
            memory: None,
            cost_tracker: None,
            event_tx: None,
            event_history: None,
            subscriptions: Arc::new(crate::rpc::subscription::SubscriptionHub::new()),
            reload_tx: None,
            gateway_shutdown_tx: None,
            approval_pending: Arc::new(ApprovalPendingMap::default()),
            tui_registry: Arc::new(TuiRegistry::new_unsigned()),
            session_repository: None,
            sop_engine: None,
            sop_driver_handles: None,
            sop_audit: None,
            hooks: None,
            #[cfg(test)]
            config_commit_pause: None,
            cert_audit,
            auth,
        })
    }

    #[cfg(test)]
    pub fn minimal_with_event_tx(
        config: Config,
        sessions: Arc<SessionStore>,
        event_tx: tokio::sync::broadcast::Sender<Value>,
    ) -> Arc<Self> {
        Self::minimal_with_events(
            config,
            sessions,
            event_tx,
            None,
            Arc::new(crate::rpc::subscription::SubscriptionHub::new()),
        )
    }

    /// Like [`Self::minimal_with_event_tx`] with a caller-built hub, so a test
    /// can use small ring caps.
    #[cfg(test)]
    pub fn minimal_with_subscription_hub(
        config: Config,
        sessions: Arc<SessionStore>,
        event_tx: tokio::sync::broadcast::Sender<Value>,
        hub: Arc<crate::rpc::subscription::SubscriptionHub>,
    ) -> Arc<Self> {
        Self::minimal_with_events(config, sessions, event_tx, None, hub)
    }

    /// Like [`Self::minimal_with_event_tx`], wired to a whole daemon-style
    /// [`EventBus`](crate::observability::EventBus): live sender and history.
    #[cfg(test)]
    pub fn minimal_with_event_bus(
        config: Config,
        sessions: Arc<SessionStore>,
        bus: &crate::observability::EventBus,
    ) -> Arc<Self> {
        Self::minimal_with_events(
            config,
            sessions,
            bus.sender().clone(),
            Some(Arc::clone(bus.history())),
            Arc::new(crate::rpc::subscription::SubscriptionHub::new()),
        )
    }

    #[cfg(test)]
    fn minimal_with_events(
        config: Config,
        sessions: Arc<SessionStore>,
        event_tx: tokio::sync::broadcast::Sender<Value>,
        event_history: Option<Arc<crate::observability::EventBuffer>>,
        subscriptions: Arc<crate::rpc::subscription::SubscriptionHub>,
    ) -> Arc<Self> {
        let auth = crate::rpc::auth::RpcInboundAuth::for_tests(&config);
        let authority = LiveConfigAuthority::for_tests(config);
        Arc::new(Self {
            config: authority.live_handle(),
            config_authority: authority.clone(),
            agent_lifecycle: authority.agent_lifecycle(),
            channel_generation_control: None,
            channel_available: |_| false,
            gateway_sessions: None,
            sessions,
            native_sessions: None,
            memory: None,
            cost_tracker: None,
            event_tx: Some(event_tx),
            event_history,
            subscriptions,
            reload_tx: None,
            gateway_shutdown_tx: None,
            approval_pending: Arc::new(ApprovalPendingMap::default()),
            tui_registry: Arc::new(TuiRegistry::new_unsigned()),
            session_repository: None,
            sop_engine: None,
            sop_driver_handles: None,
            sop_audit: None,
            hooks: None,
            #[cfg(test)]
            config_commit_pause: None,
            cert_audit: None,
            auth,
        })
    }

    #[cfg(test)]
    pub fn minimal_with_sop_engine(
        config: Config,
        sessions: Arc<SessionStore>,
        sop_engine: Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    ) -> Arc<Self> {
        let auth = crate::rpc::auth::RpcInboundAuth::for_tests(&config);
        let authority = LiveConfigAuthority::for_tests(config);
        Arc::new(Self {
            config: authority.live_handle(),
            config_authority: authority.clone(),
            agent_lifecycle: authority.agent_lifecycle(),
            channel_generation_control: None,
            channel_available: |_| false,
            gateway_sessions: None,
            sessions,
            native_sessions: None,
            memory: None,
            cost_tracker: None,
            event_tx: None,
            event_history: None,
            subscriptions: Arc::new(crate::rpc::subscription::SubscriptionHub::new()),
            reload_tx: None,
            gateway_shutdown_tx: None,
            approval_pending: Arc::new(ApprovalPendingMap::default()),
            tui_registry: Arc::new(TuiRegistry::new_unsigned()),
            session_repository: None,
            sop_engine: Some(sop_engine),
            sop_driver_handles: Some(crate::sop::SopDriverHandles::default()),
            sop_audit: None,
            hooks: None,
            #[cfg(test)]
            config_commit_pause: None,
            cert_audit: None,
            auth,
        })
    }

    /// Like [`Self::minimal_with_sop_engine`] but with the audit logger too.
    /// `sops/run` refuses without both, so the start path needs this one. The
    /// driver handles are explicit so a test can choose an open generation, a
    /// drained one, or none at all.
    #[cfg(test)]
    pub fn minimal_with_sop_engine_and_audit(
        config: Config,
        sessions: Arc<SessionStore>,
        sop_engine: Arc<std::sync::Mutex<crate::sop::SopEngine>>,
        sop_audit: Arc<crate::sop::SopAuditLogger>,
        sop_driver_handles: Option<crate::sop::SopDriverHandles>,
    ) -> Arc<Self> {
        let auth = crate::rpc::auth::RpcInboundAuth::for_tests(&config);
        let authority = LiveConfigAuthority::for_tests(config);
        Arc::new(Self {
            config: authority.live_handle(),
            config_authority: authority.clone(),
            agent_lifecycle: authority.agent_lifecycle(),
            channel_generation_control: None,
            channel_available: |_| false,
            gateway_sessions: None,
            sessions,
            native_sessions: None,
            memory: None,
            cost_tracker: None,
            event_tx: None,
            event_history: None,
            subscriptions: Arc::new(crate::rpc::subscription::SubscriptionHub::new()),
            reload_tx: None,
            gateway_shutdown_tx: None,
            approval_pending: Arc::new(ApprovalPendingMap::default()),
            tui_registry: Arc::new(TuiRegistry::new_unsigned()),
            session_repository: None,
            sop_engine: Some(sop_engine),
            sop_driver_handles,
            sop_audit: Some(sop_audit),
            hooks: None,
            config_commit_pause: None,
            cert_audit: None,
            auth,
        })
    }

    #[cfg(test)]
    pub fn minimal_with_memory(
        config: Config,
        sessions: Arc<SessionStore>,
        memory: Arc<dyn zeroclaw_api::memory_traits::Memory>,
    ) -> Arc<Self> {
        let auth = crate::rpc::auth::RpcInboundAuth::for_tests(&config);
        let authority = LiveConfigAuthority::for_tests(config);
        Arc::new(Self {
            config: authority.live_handle(),
            config_authority: authority.clone(),
            agent_lifecycle: authority.agent_lifecycle(),
            channel_generation_control: None,
            channel_available: |_| false,
            gateway_sessions: None,
            sessions,
            native_sessions: None,
            memory: Some(memory),
            cost_tracker: None,
            event_tx: None,
            event_history: None,
            subscriptions: Arc::new(crate::rpc::subscription::SubscriptionHub::new()),
            reload_tx: None,
            gateway_shutdown_tx: None,
            approval_pending: Arc::new(ApprovalPendingMap::default()),
            tui_registry: Arc::new(TuiRegistry::new_unsigned()),
            session_repository: None,
            sop_engine: None,
            sop_driver_handles: None,
            sop_audit: None,
            hooks: None,
            #[cfg(test)]
            config_commit_pause: None,
            cert_audit: None,
            auth,
        })
    }

    #[cfg(test)]
    pub fn minimal_with_cost_tracker(
        config: Config,
        sessions: Arc<SessionStore>,
        cost_tracker: Arc<CostTracker>,
    ) -> Arc<Self> {
        let auth = crate::rpc::auth::RpcInboundAuth::for_tests(&config);
        let authority = LiveConfigAuthority::for_tests(config);
        Arc::new(Self {
            config: authority.live_handle(),
            config_authority: authority.clone(),
            agent_lifecycle: authority.agent_lifecycle(),
            channel_generation_control: None,
            channel_available: |_| false,
            gateway_sessions: None,
            sessions,
            native_sessions: None,
            memory: None,
            cost_tracker: Some(cost_tracker),
            event_tx: None,
            event_history: None,
            subscriptions: Arc::new(crate::rpc::subscription::SubscriptionHub::new()),
            reload_tx: None,
            gateway_shutdown_tx: None,
            approval_pending: Arc::new(ApprovalPendingMap::default()),
            tui_registry: Arc::new(TuiRegistry::new_unsigned()),
            session_repository: None,
            sop_engine: None,
            sop_driver_handles: None,
            sop_audit: None,
            hooks: None,
            #[cfg(test)]
            config_commit_pause: None,
            cert_audit: None,
            auth,
        })
    }

    #[cfg(test)]
    pub fn for_persistence_tests(
        config: Config,
        sessions: Arc<SessionStore>,
        session_repository: Option<Arc<SessionRepository>>,
    ) -> Arc<Self> {
        let auth = crate::rpc::auth::RpcInboundAuth::for_tests(&config);
        let authority = LiveConfigAuthority::for_tests(config);
        // Persistence fixtures opt into the native engine explicitly. Keeping
        // the source detached here preserves legacy-only fixtures that seed
        // the compatibility backend before exercising uploads or memory; a
        // native fixture installs the hub after its migration setup.
        let native_sessions = None;
        Arc::new(Self {
            config: authority.live_handle(),
            config_authority: authority.clone(),
            agent_lifecycle: authority.agent_lifecycle(),
            channel_generation_control: None,
            channel_available: |_| false,
            gateway_sessions: None,
            sessions,
            native_sessions,
            memory: None,
            cost_tracker: None,
            event_tx: None,
            event_history: None,
            subscriptions: Arc::new(crate::rpc::subscription::SubscriptionHub::new()),
            reload_tx: None,
            gateway_shutdown_tx: None,
            approval_pending: Arc::new(ApprovalPendingMap::default()),
            tui_registry: Arc::new(TuiRegistry::new_unsigned()),
            session_repository,
            sop_engine: None,
            sop_driver_handles: None,
            sop_audit: None,
            hooks: None,
            #[cfg(test)]
            config_commit_pause: None,
            cert_audit: None,
            auth,
        })
    }

    #[cfg(test)]
    pub fn minimal_with_reload_controls(
        config: Config,
        sessions: Arc<SessionStore>,
        gateway_shutdown_tx: Option<tokio::sync::watch::Sender<bool>>,
        reload_tx: Option<tokio::sync::watch::Sender<bool>>,
    ) -> Arc<Self> {
        let auth = crate::rpc::auth::RpcInboundAuth::for_tests(&config);
        let authority = LiveConfigAuthority::for_tests(config);
        Arc::new(Self {
            config: authority.live_handle(),
            config_authority: authority.clone(),
            agent_lifecycle: authority.agent_lifecycle(),
            channel_generation_control: None,
            channel_available: |_| false,
            gateway_sessions: None,
            sessions,
            native_sessions: None,
            memory: None,
            cost_tracker: None,
            event_tx: None,
            event_history: None,
            subscriptions: Arc::new(crate::rpc::subscription::SubscriptionHub::new()),
            reload_tx,
            gateway_shutdown_tx,
            approval_pending: Arc::new(ApprovalPendingMap::default()),
            tui_registry: Arc::new(TuiRegistry::new_unsigned()),
            session_repository: None,
            sop_engine: None,
            sop_driver_handles: None,
            sop_audit: None,
            hooks: None,
            #[cfg(test)]
            config_commit_pause: None,
            cert_audit: None,
            auth,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;
    use zeroclaw_api::channel::{ApprovalReplyResult, ChannelApprovalResponse};

    #[test]
    fn context_for_authority_shares_the_publication_domain() {
        let authority = LiveConfigAuthority::new(Config::default());
        let queue = Arc::new(zeroclaw_infra::session_queue::SessionActorQueue::new(
            8, 30, 600,
        ));
        let sessions = Arc::new(SessionStore::new(16, queue));
        let ctx = RpcContext::for_authority(&authority, sessions);

        assert!(ctx.config.same_storage(&authority.live_handle()));
        assert!(
            ctx.config_authority
                .live_handle()
                .same_storage(&authority.live_handle())
        );
        assert_eq!(ctx.config.revision(), authority.published_revision());
    }

    /// A commit one test holds on its context must not stall another test's
    /// config writers in the same binary.
    #[tokio::test]
    async fn test_contexts_do_not_share_a_config_write_lock() {
        let sessions = || {
            Arc::new(SessionStore::new(
                16,
                Arc::new(zeroclaw_infra::session_queue::SessionActorQueue::new(
                    4, 10, 60,
                )),
            ))
        };
        let first = RpcContext::minimal(Config::default(), sessions());
        let second = RpcContext::for_persistence_tests(Config::default(), sessions(), None);

        let _held = first
            .begin_config_commit()
            .await
            .expect("a fresh context admits a commit");
        assert!(first.config_authority.config_write_lock_is_held());
        assert!(!second.config_authority.config_write_lock_is_held());
    }

    #[test]
    fn pending_map_insert_and_resolve() {
        let map = ApprovalPendingMap::default();
        let (tx, mut rx) = oneshot::channel::<ApprovalReplyResult>();
        map.insert("req-1".to_string(), "sess-1".to_string(), tx);
        assert!(map.resolve(
            "req-1",
            "sess-1",
            Ok(zeroclaw_api::channel::AttributedApprovalResponse::operator(
                ChannelApprovalResponse::Approve
            ))
        ));
        assert!(!map.contains("req-1"));
        assert_eq!(
            rx.try_recv().unwrap().unwrap().response,
            ChannelApprovalResponse::Approve
        );
    }

    #[test]
    fn pending_map_preserves_capture_failure_in_typed_result() {
        let map = ApprovalPendingMap::default();
        let (tx, mut rx) = oneshot::channel::<ApprovalReplyResult>();
        map.insert("req-error".to_string(), "sess-1".to_string(), tx);
        assert!(map.resolve(
            "req-error",
            "sess-1",
            Err(anyhow::Error::msg("approval capture failed")),
        ));
        assert_eq!(
            rx.try_recv().unwrap().unwrap_err().to_string(),
            "approval capture failed"
        );
    }

    #[test]
    fn pending_map_binds_approvals_to_their_session() {
        let map = ApprovalPendingMap::default();
        let (tx, _rx) = oneshot::channel::<ApprovalReplyResult>();
        map.insert("req-9".to_string(), "sess-42".to_string(), tx);
        assert_eq!(map.session_for("req-9").as_deref(), Some("sess-42"));
        assert_eq!(map.session_for("other"), None);
        assert!(map.resolve(
            "req-9",
            "sess-42",
            Ok(zeroclaw_api::channel::AttributedApprovalResponse::operator(
                ChannelApprovalResponse::Deny
            ))
        ));
        assert_eq!(
            map.session_for("req-9"),
            None,
            "a resolved approval is no longer bound"
        );
    }

    #[test]
    fn pending_map_resolve_unknown_key_is_noop() {
        let map = ApprovalPendingMap::default();
        assert!(!map.resolve(
            "nonexistent",
            "sess-1",
            Ok(zeroclaw_api::channel::AttributedApprovalResponse::operator(
                ChannelApprovalResponse::Deny
            ))
        ));
    }

    #[test]
    fn pending_map_insert_then_drop_is_safe() {
        let map = ApprovalPendingMap::default();
        let (tx, rx) = oneshot::channel::<ApprovalReplyResult>();
        map.insert("req-2".to_string(), "sess-2".to_string(), tx);
        drop(rx);
        assert!(!map.resolve(
            "req-2",
            "sess-2",
            Ok(zeroclaw_api::channel::AttributedApprovalResponse::operator(
                ChannelApprovalResponse::Approve
            ))
        ));
        assert!(!map.contains("req-2"));
    }

    #[test]
    fn replaced_registration_rejects_stale_resolution_and_guard_cleanup() {
        let map = Arc::new(ApprovalPendingMap::default());
        let (old_tx, old_rx) = oneshot::channel();
        let old_guard = map.register("reused".into(), "owner".into(), old_tx);
        let old = map.registration_for("reused").expect("old registration");
        let (new_tx, mut new_rx) = oneshot::channel();
        let new_guard = map.register("reused".into(), "owner".into(), new_tx);
        assert!(matches!(
            map.take_registered("reused", "owner", &old),
            Err(ApprovalResolution::StaleRegistration)
        ));
        drop(old_guard);
        drop(old_rx);
        assert!(map.contains("reused"));
        assert!(new_rx.try_recv().is_err());
        assert!(map.resolve(
            "reused",
            "owner",
            Ok(zeroclaw_api::channel::AttributedApprovalResponse::operator(
                ChannelApprovalResponse::Deny
            ))
        ));
        assert_eq!(
            new_rx
                .try_recv()
                .expect("new response")
                .expect("approval reply")
                .response,
            ChannelApprovalResponse::Deny
        );
        drop(new_guard);
    }

    #[test]
    fn pending_map_remove_drops_stale_request() {
        let map = ApprovalPendingMap::default();
        let (tx, _rx) = oneshot::channel::<ApprovalReplyResult>();
        map.insert("req-3".to_string(), "sess-3".to_string(), tx);
        assert!(map.contains("req-3"));
        assert!(map.remove("req-3"));
        assert!(!map.contains("req-3"));
        assert!(!map.remove("req-3"));
    }

    #[test]
    fn pending_guard_drop_removes_registered_request() {
        let map = Arc::new(ApprovalPendingMap::default());
        let (tx, _rx) = oneshot::channel::<ApprovalReplyResult>();
        let guard = map.register("req-4".to_string(), "sess-4".to_string(), tx);
        assert!(map.contains("req-4"));
        drop(guard);
        assert!(!map.contains("req-4"));
    }

    #[test]
    fn replaced_registration_cannot_be_taken_or_removed_by_the_old_guard() {
        let map = Arc::new(ApprovalPendingMap::default());
        let (old_tx, _old_rx) = oneshot::channel();
        let old_guard = map.register("reused".into(), "owner".into(), old_tx);
        let old = map.registration_for("reused").unwrap();
        let (new_tx, mut new_rx) = oneshot::channel();
        let new_guard = map.register("reused".into(), "owner".into(), new_tx);

        assert!(matches!(
            map.take_registered("reused", "owner", &old),
            Err(ApprovalResolution::StaleRegistration)
        ));
        drop(old_guard);
        assert!(map.contains("reused"));
        assert!(matches!(
            new_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(map.resolve(
            "reused",
            "owner",
            Ok(zeroclaw_api::channel::AttributedApprovalResponse::operator(
                ChannelApprovalResponse::Deny,
            )),
        ));
        assert_eq!(
            new_rx.try_recv().unwrap().unwrap().response,
            ChannelApprovalResponse::Deny
        );
        drop(new_guard);
        assert!(!map.contains("reused"));
    }

    #[test]
    fn pending_guard_can_be_disarmed_after_resolution() {
        let map = Arc::new(ApprovalPendingMap::default());
        let (tx, _rx) = oneshot::channel::<ApprovalReplyResult>();
        let mut guard = map.register("req-5".to_string(), "sess-5".to_string(), tx);
        assert!(map.resolve(
            "req-5",
            "sess-5",
            Ok(zeroclaw_api::channel::AttributedApprovalResponse::operator(
                ChannelApprovalResponse::Approve
            ))
        ));
        guard.disarm();
        drop(guard);
        assert!(!map.contains("req-5"));
    }

    #[test]
    fn pending_map_rejects_foreign_session_without_consuming_request() {
        let map = ApprovalPendingMap::default();
        let (tx, mut rx) = oneshot::channel::<ApprovalReplyResult>();
        map.insert("req-6".to_string(), "sess-owner".to_string(), tx);

        assert!(!map.resolve(
            "req-6",
            "sess-foreign",
            Ok(zeroclaw_api::channel::AttributedApprovalResponse::operator(
                ChannelApprovalResponse::Approve
            ))
        ));
        assert!(map.contains("req-6"));
        assert!(rx.try_recv().is_err());
        assert!(map.resolve(
            "req-6",
            "sess-owner",
            Ok(zeroclaw_api::channel::AttributedApprovalResponse::operator(
                ChannelApprovalResponse::Deny
            ))
        ));
        assert_eq!(
            rx.try_recv().unwrap().unwrap().response,
            ChannelApprovalResponse::Deny
        );
    }
}
