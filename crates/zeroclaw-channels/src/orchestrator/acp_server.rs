//! ACP (Agent Control Protocol) Server — JSON-RPC 2.0 over stdio.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, watch};
use uuid::Uuid;
use zeroclaw_api::agent::ToolArtifact;
use zeroclaw_api::elicitation::ElicitationCapabilities;
use zeroclaw_api::ingress::{IngressContext, SourceClass, Transport, TrustClass, TurnOrigin};
pub use zeroclaw_api::jsonrpc::RpcOutbound;
use zeroclaw_api::jsonrpc::error_codes::*;
use zeroclaw_api::jsonrpc::{
    ACP_PROTOCOL_VERSION, JsonRpcError, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
};
use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage};
use zeroclaw_api::plan::PlanEntry;
use zeroclaw_config::schema::{Config, ResolvedContextLimits};
use zeroclaw_infra::acp_session_store::{
    AcpSessionData, AcpSessionRestore, AcpSessionStore, AcpTurnBoundary,
};
use zeroclaw_memory::Memory;
use zeroclaw_providers::SafeguardFallbackNotice;
use zeroclaw_providers::turn_accounting::{
    ContextDisplay, SafeguardFallbackDisplay, UsageFold, done_frame_context_limits,
};
use zeroclaw_runtime::agent::SteeringInput;
use zeroclaw_runtime::agent::agent::{Agent, TurnEvent};
use zeroclaw_runtime::cost::CostTracker;
use zeroclaw_runtime::rpc::types::{PlanPersistenceOperation, PlanPersistenceStatus};
use zeroclaw_runtime::tools::CanvasStore;

use super::acp_embedded;
use super::consolidation::build_consolidation_model;
use crate::acp_channel::AcpChannel;

/// One provider-seed row paired with the index of the stored client row it
/// came from. The single derived view `session/load` uses to align client
/// replay with the retained provider boundary: cancellation filtering,
/// unmatched-call repair, and whole-turn trimming all drop or reshape seed
/// rows, so replay follows the provenance instead of a scalar position.
type SeededMessage = (ConversationMessage, usize);

/// Terminal result of a `session/prompt` turn, returned by the per-session turn
/// task after it has already persisted the outcome's transcript while holding
/// the session lock. The outer handler only needs to render the client-facing
/// response, notifications, and logs from it — persistence is done.
enum TerminalOutcome {
    Success {
        response: String,
        transcript_persisted: bool,
        provider_name: String,
        model: String,
        live_provider_ref: String,
        final_context_limits: Option<ResolvedContextLimits>,
        fallback_limits: Option<ResolvedContextLimits>,
        safeguard_fallback: Option<SafeguardFallbackNotice>,
        consolidation_target: Option<(Arc<dyn Memory>, String, String)>,
    },
    Cancelled {
        persist_error: Option<String>,
    },
    Failed {
        /// Raw diagnostic, for the failure log line.
        error: String,
        /// The wire error, built in the turn task where the `anyhow::Error` is
        /// still live, so the localized delivery projection reaches the client
        /// instead of the raw diagnostic.
        rpc_error: RpcError,
        persist_error: Option<String>,
    },
}

// ── Configuration ────────────────────────────────────────────────

/// ACP server configuration (optional `[acp]` section in config.toml).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AcpServerConfig {
    /// Maximum number of concurrent sessions. Default: 10.
    pub max_sessions: usize,
    /// Session inactivity timeout in seconds. Default: 3600 (1 hour).
    pub session_timeout_secs: u64,
}

impl Default for AcpServerConfig {
    fn default() -> Self {
        Self {
            max_sessions: 10,
            session_timeout_secs: 3600,
        }
    }
}

/// Daemon-scoped ACP session lifecycle. Gateway connections share one domain
/// so finalization gates and exclusive live-session leases survive reconnects.
/// Standalone servers keep a private domain.
pub struct AcpLifecycleDomain {
    session_gates: Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    live_owners: std::sync::Mutex<HashMap<String, u64>>,
    /// Current connection that holds each live session. Reconnect adoption
    /// follows this holder so a second disconnect can still find the session
    /// after the original turn server has released its map entry.
    live_holders: std::sync::Mutex<HashMap<String, Weak<AcpServer>>>,
    next_owner: AtomicU64,
    /// Test-only pause immediately before a connection releases a live-session
    /// claim. Lets a regression park close/stop in the claim-release window.
    #[cfg(test)]
    claim_release_barrier: std::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
}

impl Default for AcpLifecycleDomain {
    fn default() -> Self {
        Self {
            session_gates: Arc::new(std::sync::Mutex::new(HashMap::new())),
            live_owners: std::sync::Mutex::new(HashMap::new()),
            live_holders: std::sync::Mutex::new(HashMap::new()),
            next_owner: AtomicU64::new(1),
            #[cfg(test)]
            claim_release_barrier: std::sync::Mutex::new(None),
        }
    }
}

impl AcpLifecycleDomain {
    fn allocate_owner(&self) -> u64 {
        self.next_owner.fetch_add(1, Ordering::Relaxed)
    }

    #[cfg(test)]
    fn set_claim_release_barrier(&self, barrier: Arc<tokio::sync::Barrier>) {
        *self.claim_release_barrier.lock().expect(
            "claim_release_barrier lock poisoned — invariant: test-only pause install is a short assignment",
        ) = Some(barrier);
    }

    #[cfg(test)]
    async fn wait_claim_release_barrier(&self) {
        let barrier = self
            .claim_release_barrier
            .lock()
            .expect(
                "claim_release_barrier lock poisoned — invariant: test-only pause lookup is a short clone",
            )
            .clone();
        if let Some(barrier) = barrier {
            barrier.wait().await;
            barrier.wait().await;
        }
    }
}

/// Per-session runtime policy controlling long-term memory, MCP initialization,
/// external channel seeding, and persisted `interaction_surface`.
///
/// [`Default`] preserves the existing standalone/IDE ACP defaults:
/// - `exclude_memory = true` (context comes from persisted session history)
/// - `enable_mcp = None` (follows `[agents.<alias>].acp_enable_mcp`)
/// - `seed_external_channels = false`
/// - `interaction_surface = None`
///
/// [`Self::webchat`] gives WebChat sessions the agent's full configured runtime
/// (memory, MCP bundles, external channels) while tagging the session with
/// `interaction_surface = Some("webchat")` so `session/load` and
/// `session/resume` restore the exact same policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcpSessionPolicy {
    pub exclude_memory: bool,
    /// `Some(true)` forces MCP initialization for the session; `Some(false)`
    /// disables it; `None` defers to `[agents.<alias>].acp_enable_mcp`.
    pub enable_mcp: Option<bool>,
    pub seed_external_channels: bool,
    pub interaction_surface: Option<&'static str>,
}

impl Default for AcpSessionPolicy {
    fn default() -> Self {
        Self {
            exclude_memory: true,
            enable_mcp: None,
            seed_external_channels: false,
            interaction_surface: None,
        }
    }
}

impl AcpSessionPolicy {
    /// Policy for WebChat sessions: runs the agent with its configured
    /// long-term memory, MCP bundles, and external channel tools.
    pub const fn webchat() -> Self {
        Self {
            exclude_memory: false,
            enable_mcp: Some(true),
            seed_external_channels: true,
            interaction_surface: Some("webchat"),
        }
    }

    /// Map a known, allowlisted `interaction_surface` string back to its
    /// runtime policy. Unknown values return `None` so untrusted input cannot
    /// inject arbitrary surface strings.
    pub fn from_interaction_surface(surface: Option<&str>) -> Option<Self> {
        match surface.map(str::trim) {
            Some("webchat") => Some(Self::webchat()),
            _ => None,
        }
    }

    fn resolved_enable_mcp(self, config: &Config, agent_alias: &str) -> bool {
        self.enable_mcp
            .unwrap_or_else(|| config.agent(agent_alias).is_some_and(|a| a.acp_enable_mcp))
    }
}

// ── Session state ────────────────────────────────────────────────

/// Only rows whose terminal write failed remain here between turns. The
/// session lock owns retry order, including a cut that has yet to commit.
#[derive(Default)]
struct PendingTranscript {
    rows: Arc<Vec<ConversationMessage>>,
    replace: bool,
}

struct Session {
    pending_transcript: PendingTranscript,
    consolidation_memory: Option<Arc<dyn Memory>>,
    agent: Agent,
    _lifecycle_lease: zeroclaw_runtime::live_config_authority::AgentSessionLease,
    /// `LiveConfig` revision that constructed `agent` (`None` in standalone mode).
    config_revision: Option<zeroclaw_config::live::ConfigRevision>,
    /// Lifecycle alias generation reserved when `agent` was constructed.
    alias_generation: u64,
    last_active: Instant,
    /// Model-provider ref (e.g. `"anthropic.default"`) for attributable span logs.
    model_provider: String,
    /// Model identifier (e.g. `"claude-sonnet-4-6"`) for attributable span logs.
    model: String,
    /// Session cwd / workspace jail root (absolute), used for embedded blob materialization.
    workspace_dir: String,
    /// Whether the current consecutive ACP plan-write failure episode has
    /// already emitted a `_zeroclaw/plan_persistence` notice for this session.
    /// Reset once a durable plan write succeeds so a later failure notifies again.
    plan_write_failure_notified: bool,
}

impl Session {
    fn record_plan_write_result(&mut self, succeeded: bool) -> bool {
        if succeeded {
            self.plan_write_failure_notified = false;
            false
        } else if self.plan_write_failure_notified {
            false
        } else {
            self.plan_write_failure_notified = true;
            true
        }
    }
}

/// Live session handle. `agent_alias` is the canonical immutable alias for
/// this session and is readable without taking `session`'s mutex, including
/// while a prompt holds that lock.
#[derive(Clone)]
struct LiveSession {
    agent_alias: Arc<str>,
    session: Arc<Mutex<Session>>,
}

impl LiveSession {
    fn new(agent_alias: impl Into<Arc<str>>, session: Session) -> Arc<Self> {
        Arc::new(Self {
            agent_alias: agent_alias.into(),
            session: Arc::new(Mutex::new(session)),
        })
    }
}

// ── ACP Server ───────────────────────────────────────────────────

enum ConfigSource {
    Standalone(Box<Config>),
    Live(zeroclaw_config::live::LiveConfigHandle),
}

/// Operator-only facts about a live session's installed route.
pub struct OperatorRouteMeta {
    /// Whether Codex usage checks apply to the route.
    pub codex_usage_available: bool,
    /// The primary route, already in its `_meta.zeroclaw` JSON shape.
    pub active_route: Value,
}

/// Describe a live session's installed route. `None` keeps the fields off the
/// result, for callers who may not see them.
pub type OperatorRouteProbe = Arc<dyn Fn(&Agent) -> Option<OperatorRouteMeta> + Send + Sync>;

pub struct AcpServer {
    /// Set by a transport whose client shows a usage control.
    operator_route_probe: Option<OperatorRouteProbe>,
    /// The sole authority for `Config`-backed settings. Managed stdio and
    /// gateway ACP resolve their shared authority's config.
    config_source: ConfigSource,
    agent_lifecycle: zeroclaw_runtime::live_config_authority::AgentLifecycleCoordinator,
    acp_config: AcpServerConfig,
    sessions: Arc<Mutex<HashMap<String, Arc<LiveSession>>>>,
    rpc: Arc<RpcOutbound>,
    /// Receiver for the writer task. Pulled out (replaced with `None`) the
    /// first time `run()` starts the writer loop.
    writer_rx: std::sync::Mutex<Option<mpsc::Receiver<String>>>,
    cancel_tokens: Arc<std::sync::Mutex<HashMap<String, tokio_util::sync::CancellationToken>>>,
    /// Active mid-turn steering senders keyed by `session_id`. Populated while
    /// a `session/prompt` turn is in flight and removed when the turn ends.
    steering_senders: Arc<std::sync::Mutex<HashMap<String, mpsc::Sender<SteeringInput>>>>,
    /// Tracks session IDs currently being loaded/resumed (between the initial
    /// check and the final insert into `sessions`). Used to prevent duplicate
    /// concurrent restores of the same session and to count in-flight slots
    /// against `max_sessions`.
    loading_sessions: Arc<tokio::sync::Mutex<HashSet<String>>>,
    /// Per-session finalization gate. A `session/prompt` turn holds its session's
    /// gate from the moment it starts until its terminal transcript is committed;
    /// `session/load`/`session/resume` acquire the same gate before reading the
    /// store. This keeps a session non-loadable while a prompt is starting or
    /// persisting — even in the window after `session/close`/`session/stop` have
    /// removed the live map entry — so a concurrent restore cannot seed a
    /// replacement agent from pre-append rows. Keyed by session id. Close, stop,
    /// rejected restore, idle reaping, and connection release reclaim entries
    /// the map solely owns. Gateway connections share this map through
    /// [`AcpLifecycleDomain`].
    session_gates: Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    /// Shared lifecycle owner for gates and exclusive live-session leases.
    lifecycle: Arc<AcpLifecycleDomain>,
    /// Connection identity inside [`Self::lifecycle`]. A live session may be
    /// restored on another connection only after this owner releases it.
    owner_id: u64,
    /// Counts from admission through completion, keyed by session. Requests
    /// without a session ID still participate in the final connection drain.
    inflight_requests: watch::Sender<HashMap<String, usize>>,
    /// False after this connection's input loop ends. A same-principal
    /// reconnect may adopt a still-live session only after this flips.
    connection_live: AtomicBool,
    /// Weak handle used to publish this server as the live holder of a session.
    holder_self: OnceLock<Weak<AcpServer>>,
    store: Option<Arc<AcpSessionStore>>,
    /// Shared canvas store from the gateway / daemon supervisor.  When set,
    /// agents created by this server write canvas frames to the same store
    /// that `/ws/canvas/:id` WebSocket subscribers read from.  `None` in
    /// standalone `zeroclaw acp` mode where no gateway is running.
    canvas_store: Option<CanvasStore>,
    /// Shared SOP engine from the daemon. `None` in standalone mode — agents
    /// build their own engine from config.
    sop_engine: Option<Arc<std::sync::Mutex<zeroclaw_runtime::sop::SopEngine>>>,
    sop_audit: Option<Arc<zeroclaw_runtime::sop::SopAuditLogger>>,
    /// Shared cost tracker from the gateway. When `None`, turns fall back to
    /// `CostTracker::get_or_init_global`.
    cost_tracker: Option<Arc<CostTracker>>,
    /// Default runtime policy for new sessions (and restores whose persisted
    /// `interaction_surface` is absent). Defaults to standalone/IDE behavior so
    /// existing ACP clients are unaffected.
    default_session_policy: AcpSessionPolicy,
    /// Whether callers may opt into [`AcpSessionPolicy::webchat`] via
    /// `interactionSurface: "webchat"` on `session/new`. Defaults to `false`
    /// (closed) so standalone/IDE ACP servers do not let untrusted clients
    /// escalate into persistent memory, MCP bundles, and external channels.
    allow_webchat_policy: bool,
    /// Optional authenticated principal id for scoped gateway sessions.
    /// `None` for unscoped/operator sessions; `Some(id)` stamps created
    /// sessions and restricts list/rename/load/resume to that exact principal.
    principal_id: Option<String>,
    scoped_grants:
        Option<Arc<dyn Fn() -> Option<zeroclaw_api::grants::ResolvedGrants> + Send + Sync>>,
    /// Process- or connection-scoped default agent alias (`--agent` for
    /// standalone ACP or `?agent=` on the gateway endpoint). Slots into the
    /// `session/new` alias precedence chain between an explicit `agentAlias`
    /// and `[acp].default_agent`. Not a config change: it only supplies the
    /// default for new sessions (restore keeps the operator-controlled chain).
    connection_default_agent: Option<String>,
    client_elicitation_caps: std::sync::RwLock<ElicitationCapabilities>,
}

impl AcpServer {
    /// Create a stdio server retaining the caller's config and lifecycle authority.
    pub fn new_stdio_with_authority(
        authority: &zeroclaw_runtime::LiveConfigAuthority,
        acp_config: AcpServerConfig,
        store: Option<Arc<AcpSessionStore>>,
    ) -> Self {
        let (writer_tx, writer_rx) = mpsc::channel::<String>(256);
        Self::with_writer(
            ConfigSource::Live(authority.live_handle()),
            authority.agent_lifecycle(),
            acp_config,
            writer_tx,
            Some(writer_rx),
            store,
        )
    }

    pub fn new(config: Config, acp_config: AcpServerConfig) -> Self {
        let (writer_tx, writer_rx) = mpsc::channel::<String>(256);
        Self::with_writer(
            ConfigSource::Standalone(Box::new(config)),
            Default::default(),
            acp_config,
            writer_tx,
            Some(writer_rx),
            None,
        )
    }

    pub fn new_with_writer(
        config: Config,
        acp_config: AcpServerConfig,
        writer_tx: mpsc::Sender<String>,
    ) -> Self {
        Self::with_writer(
            ConfigSource::Standalone(Box::new(config)),
            Default::default(),
            acp_config,
            writer_tx,
            None,
            None,
        )
    }

    pub fn new_with_store(
        config: Config,
        acp_config: AcpServerConfig,
        store: Arc<AcpSessionStore>,
    ) -> Self {
        let (writer_tx, writer_rx) = mpsc::channel::<String>(256);
        Self::with_writer(
            ConfigSource::Standalone(Box::new(config)),
            Default::default(),
            acp_config,
            writer_tx,
            Some(writer_rx),
            Some(store),
        )
    }

    pub fn new_with_writer_and_store(
        config: Config,
        acp_config: AcpServerConfig,
        writer_tx: mpsc::Sender<String>,
        store: Arc<AcpSessionStore>,
    ) -> Self {
        Self::with_writer(
            ConfigSource::Standalone(Box::new(config)),
            Default::default(),
            acp_config,
            writer_tx,
            None,
            Some(store),
        )
    }

    /// Create a gateway-backed ACP server without durable session storage.
    ///
    /// The server retains no parallel `Config` clone and resolves an on-demand
    /// view whenever it handles a request.
    pub fn new_with_live_config_and_writer(
        live_config: zeroclaw_config::live::LiveConfigHandle,
        agent_lifecycle: zeroclaw_runtime::live_config_authority::AgentLifecycleCoordinator,
        acp_config: AcpServerConfig,
        writer_tx: mpsc::Sender<String>,
    ) -> Self {
        Self::with_writer(
            ConfigSource::Live(live_config),
            agent_lifecycle,
            acp_config,
            writer_tx,
            None,
            None,
        )
    }

    /// Create a gateway-backed ACP server with durable session storage.
    ///
    /// The server retains no parallel `Config` clone and resolves an on-demand
    /// view whenever it handles a request.
    pub fn new_with_live_config_and_writer_and_store(
        live_config: zeroclaw_config::live::LiveConfigHandle,
        agent_lifecycle: zeroclaw_runtime::live_config_authority::AgentLifecycleCoordinator,
        acp_config: AcpServerConfig,
        writer_tx: mpsc::Sender<String>,
        store: Arc<AcpSessionStore>,
    ) -> Self {
        Self::with_writer(
            ConfigSource::Live(live_config),
            agent_lifecycle,
            acp_config,
            writer_tx,
            None,
            Some(store),
        )
    }

    fn with_writer(
        config_source: ConfigSource,
        agent_lifecycle: zeroclaw_runtime::live_config_authority::AgentLifecycleCoordinator,
        acp_config: AcpServerConfig,
        writer_tx: mpsc::Sender<String>,
        writer_rx: Option<mpsc::Receiver<String>>,
        store: Option<Arc<AcpSessionStore>>,
    ) -> Self {
        let lifecycle = Arc::new(AcpLifecycleDomain::default());
        let owner_id = lifecycle.allocate_owner();
        Self {
            config_source,
            agent_lifecycle,
            acp_config,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            rpc: Arc::new(RpcOutbound::new(writer_tx)),
            writer_rx: std::sync::Mutex::new(writer_rx),
            cancel_tokens: Arc::new(std::sync::Mutex::new(HashMap::new())),
            steering_senders: Arc::new(std::sync::Mutex::new(HashMap::new())),
            loading_sessions: Arc::new(tokio::sync::Mutex::new(HashSet::new())),
            session_gates: Arc::clone(&lifecycle.session_gates),
            lifecycle,
            owner_id,
            inflight_requests: watch::Sender::new(HashMap::new()),
            connection_live: AtomicBool::new(true),
            holder_self: OnceLock::new(),
            store,
            canvas_store: None,
            sop_engine: None,
            sop_audit: None,
            cost_tracker: None,
            default_session_policy: AcpSessionPolicy::default(),
            allow_webchat_policy: false,
            principal_id: None,
            scoped_grants: None,
            connection_default_agent: None,
            operator_route_probe: None,
            client_elicitation_caps: std::sync::RwLock::new(ElicitationCapabilities::default()),
        }
    }

    fn config_snapshot_with_revision(
        &self,
    ) -> (Config, Option<zeroclaw_config::live::ConfigRevision>) {
        match &self.config_source {
            ConfigSource::Standalone(config) => (config.as_ref().clone(), None),
            ConfigSource::Live(config) => {
                let (snapshot, revision) = config.snapshot_with_revision();
                (snapshot, Some(revision))
            }
        }
    }

    fn config_snapshot(&self) -> Config {
        self.config_snapshot_with_revision().0
    }

    fn client_elicitation_capabilities(&self) -> ElicitationCapabilities {
        match self.client_elicitation_caps.read() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    fn set_client_elicitation_capabilities(&self, capabilities: ElicitationCapabilities) {
        let mut current = match self.client_elicitation_caps.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *current = capabilities;
    }

    fn resolve_new_session_policy(
        &self,
        params: &Value,
    ) -> std::result::Result<AcpSessionPolicy, RpcError> {
        let requested_surface = params
            .get("interactionSurface")
            .or_else(|| params.get("interaction_surface"))
            .or_else(|| {
                params
                    .get("_meta")
                    .and_then(|m| m.get("zeroclaw"))
                    .and_then(|z| z.get("surface"))
            })
            .and_then(Value::as_str);
        match AcpSessionPolicy::from_interaction_surface(requested_surface) {
            Some(policy) if policy == AcpSessionPolicy::webchat() => {
                if self.allow_webchat_policy
                    || self.default_session_policy == AcpSessionPolicy::webchat()
                {
                    Ok(policy)
                } else {
                    Err(RpcError {
                        code: FORBIDDEN,
                        message: "WebChat session policy is not enabled on this ACP endpoint"
                            .to_string(),
                        data: None,
                    })
                }
            }
            Some(policy) => Ok(policy),
            None => Ok(self.default_session_policy),
        }
    }

    fn resolve_restored_session_policy(&self, persisted_surface: Option<&str>) -> AcpSessionPolicy {
        match AcpSessionPolicy::from_interaction_surface(persisted_surface) {
            Some(policy)
                if policy == AcpSessionPolicy::webchat()
                    && !self.allow_webchat_policy
                    && self.default_session_policy != AcpSessionPolicy::webchat() =>
            {
                self.default_session_policy
            }
            Some(policy) => policy,
            None => self.default_session_policy,
        }
    }

    async fn build_agent(
        &self,
        config: &Config,
        agent_alias: &str,
        workspace_dir: &std::path::Path,
        policy: AcpSessionPolicy,
    ) -> Result<(Agent, Option<Arc<dyn Memory>>)> {
        use zeroclaw_runtime::composition::{MemoryRequest, RuntimeCapabilities};
        let posture = if let Some(resolve) = &self.scoped_grants {
            let grants = resolve()
                .filter(|g| g.may_use_agent(agent_alias))
                .ok_or_else(|| anyhow::Error::msg("ACP agent access revoked"))?;
            anyhow::ensure!(
                self.connection_default_agent.as_deref() == Some(agent_alias),
                "ACP agent is outside this connection's grant"
            );
            Some(zeroclaw_runtime::rpc::dispatch::principal_tool_posture(
                &grants,
            ))
        } else {
            None
        };
        let capabilities = RuntimeCapabilities::config_backed(config);
        let memory = capabilities
            .memory
            .memory(&MemoryRequest {
                config,
                agent_alias,
            })
            .await?;
        let consolidation_memory =
            (!policy.exclude_memory && config.memory.auto_save && memory.name() != "none")
                .then(|| Arc::clone(&memory));
        let live = match &self.config_source {
            ConfigSource::Live(handle) => Some(handle.clone()),
            ConfigSource::Standalone(_) => None,
        };
        let execution = live.as_ref().map(|handle| {
            zeroclaw_runtime::AgentExecutionCapability::from_parts(
                handle.clone(),
                self.agent_lifecycle.clone(),
            )
        });
        let mut agent = Agent::from_acp_session_with_capabilities(
            config,
            agent_alias,
            workspace_dir,
            memory,
            self.principal_id.is_none() && policy.resolved_enable_mcp(config, agent_alias),
            policy.exclude_memory,
            &capabilities,
            posture.as_ref().and_then(|p| p.tool_ceiling.clone()),
            self.sop_engine.clone().map(Into::into),
            self.sop_audit.clone().map(Into::into),
            self.canvas_store.clone(),
            self.store.clone(),
            live,
            execution,
        )
        .await?;
        let consolidation_memory = if let Some(owner) = &self.principal_id {
            let scope = zeroclaw_api::memory_traits::PrincipalScope::new(owner.clone())
                .with_agent(Some(agent_alias.to_owned()));
            agent.route_memory_to_principal(scope.clone())?;
            consolidation_memory.map(|memory| {
                Arc::new(zeroclaw_memory::PrincipalPlaneMemory::new(memory, scope))
                    as Arc<dyn Memory>
            })
        } else {
            consolidation_memory
        };
        if let Some(posture) = posture {
            agent.apply_principal_tool_posture(posture);
        }
        Ok((agent, consolidation_memory))
    }

    fn apply_session_policy_to_agent(
        &self,
        config: &Config,
        agent_alias: &str,
        agent: &mut Agent,
        session_id: &str,
        policy: AcpSessionPolicy,
    ) {
        if !policy.exclude_memory {
            agent.set_memory_session_id(Some(zeroclaw_api::session_keys::sanitize_session_key(
                session_id,
            )));
        }
        if self.principal_id.is_none() && policy.seed_external_channels {
            let ch = agent.channel_handles();
            let published = super::CRON_CHANNEL_REGISTRY
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let available = published.unwrap_or_else(|| {
                let live = match &self.config_source {
                    ConfigSource::Live(live) => live.clone(),
                    ConfigSource::Standalone(_) => {
                        zeroclaw_config::live::LiveConfig::new(config.clone()).handle()
                    }
                };
                let clients = super::collect_configured_channels(&live, "", &[], None, None, None);
                Arc::new(super::configured_channel_map(&clients))
            });
            for (name, channel) in super::channel_map_for_agent(config, agent_alias, &available) {
                ch.register_channel(name, channel);
            }
        }
    }

    /// Set the process- or connection-scoped default agent alias (`--agent`
    /// for standalone ACP or `?agent=` on the gateway endpoint). Blank values
    /// are treated as absent. The alias is validated at `session/new` with the
    /// same dispatchable-agent checks as an explicit `agentAlias`. Restore
    /// paths ignore this value.
    pub fn with_connection_default_agent(mut self, alias: Option<String>) -> Self {
        self.connection_default_agent = alias
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self
    }

    /// Attach the shared gateway [`CanvasStore`] so that agents created by
    /// this server write canvas frames to the same store that the
    /// `/ws/canvas/:id` WebSocket endpoint serves.
    pub fn with_canvas_store(mut self, canvas_store: CanvasStore) -> Self {
        self.canvas_store = Some(canvas_store);
        self
    }

    /// Attach the shared SOP engine from the daemon so that agents created by
    /// this server share a single SOP engine with the rest of the daemon.
    pub fn with_sop_engine(
        mut self,
        sop_engine: Option<Arc<std::sync::Mutex<zeroclaw_runtime::sop::SopEngine>>>,
        sop_audit: Option<Arc<zeroclaw_runtime::sop::SopAuditLogger>>,
    ) -> Self {
        self.sop_engine = sop_engine;
        self.sop_audit = sop_audit;
        self
    }

    /// Attach the shared gateway [`CostTracker`] so ACP turns record spend into
    /// the same tracker instance the rest of the gateway reads from.
    pub fn with_cost_tracker(mut self, cost_tracker: Option<Arc<CostTracker>>) -> Self {
        self.cost_tracker = cost_tracker;
        self
    }

    /// Override the default [`AcpSessionPolicy`] for sessions created or
    /// restored without an explicit persisted `interaction_surface`.
    pub fn with_default_session_policy(mut self, policy: AcpSessionPolicy) -> Self {
        self.default_session_policy = policy;
        self
    }

    /// Allow callers on this endpoint to opt into [`AcpSessionPolicy::webchat`]
    /// via `interactionSurface: "webchat"`. Disabled by default for standalone
    /// stdio/IDE ACP servers; enabled by the gateway `/acp` handler.
    pub fn with_allow_webchat_policy(mut self, allow: bool) -> Self {
        self.allow_webchat_policy = allow;
        self
    }

    /// Share a daemon-scoped lifecycle domain with this connection. Call
    /// before the server handles requests so gates and live-session leases
    /// are visible to every connection on the same domain.
    pub fn with_lifecycle_domain(mut self, domain: Arc<AcpLifecycleDomain>) -> Self {
        self.owner_id = domain.allocate_owner();
        self.session_gates = Arc::clone(&domain.session_gates);
        self.lifecycle = domain;
        self
    }

    /// Scope all session creation, listing, renaming, and restoration on this
    /// server instance to an authenticated principal (`None` = operator/unscoped).
    pub fn with_principal_id(mut self, principal_id: Option<String>) -> Self {
        self.principal_id = principal_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self
    }

    /// Report `_meta.zeroclaw.codexUsageAvailable` and
    /// `_meta.zeroclaw.activeRoute` on session creation, resume and prompt
    /// results, and in the `data` of prompt errors.
    pub fn with_operator_route_probe(mut self, probe: Option<OperatorRouteProbe>) -> Self {
        self.operator_route_probe = probe;
        self
    }

    /// Resolve the authenticated dashboard caller's current grants at agent admission.
    pub fn with_scoped_grants(
        mut self,
        grants: Option<Arc<dyn Fn() -> Option<zeroclaw_api::grants::ResolvedGrants> + Send + Sync>>,
    ) -> Self {
        self.scoped_grants = grants;
        self
    }

    /// Cancel all currently running turns on this server instance (used when
    /// a dashboard session is revoked or signed out mid-turn).
    pub fn cancel_active_turns(&self) {
        let tokens: Vec<_> = self
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops")
            .values()
            .cloned()
            .collect();
        for token in tokens {
            token.cancel();
        }
    }

    /// Run the ACP server, reading JSON-RPC requests from stdin and writing
    /// responses/notifications to stdout.
    pub async fn run(self: Arc<Self>) -> Result<()> {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_category(::zeroclaw_log::EventCategory::Channel),
            &format!(
                "ACP server starting (max_sessions={}, timeout={}s)",
                self.acp_config.max_sessions, self.acp_config.session_timeout_secs
            )
        );

        // Pull the writer-rx out of self so we can move it into the writer
        // task. Subsequent `run()` calls would have nothing to drive — but
        // `run()` is normally invoked once per process.
        let writer_rx = self
            .writer_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_category(::zeroclaw_log::EventCategory::Channel)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "ACP server writer already started"
                );
                anyhow::Error::msg("ACP server writer already started")
            })?;
        zeroclaw_spawn::spawn!(writer_task(writer_rx));

        self.spawn_session_reaper();

        // Read newline-delimited JSON-RPC from the process's real stdin.
        // Factored into `serve_reader` so tests can drive the exact same
        // framing loop with an in-memory pipe instead of the stdin handle.
        self.serve_reader(tokio::io::stdin()).await?;

        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_category(::zeroclaw_log::EventCategory::Channel),
            "ACP server: stdin closed, shutting down"
        );

        Ok(())
    }

    /// Keep idle sessions reaped without pinning `AcpServer` after `run`
    /// returns and the caller drops its last handle.
    fn spawn_session_reaper(self: &Arc<Self>) {
        let reaper = Arc::downgrade(self);
        zeroclaw_spawn::spawn!(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            loop {
                interval.tick().await;
                let Some(reaper) = reaper.upgrade() else {
                    break;
                };
                reaper.reap_expired_sessions().await;
            }
        });
    }

    /// Read newline-delimited JSON-RPC requests from `reader`, dispatching each
    /// non-empty line through the shared `process_line` path. This is the exact
    /// framing loop the stdio front door uses: `run()` calls it with the
    /// process's real stdin, and tests drive it with an in-memory pipe to prove
    /// `session/new` end-to-end through the stdio surface.
    async fn serve_reader<R>(self: &Arc<Self>, reader: R) -> Result<()>
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        loop {
            line.clear();
            let bytes_read = reader.read_line(&mut line).await?;
            if bytes_read == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            self.process_line(trimmed).await;
        }
        Ok(())
    }

    pub async fn run_messages(self: Arc<Self>, mut input_rx: mpsc::Receiver<String>) -> Result<()> {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_category(::zeroclaw_log::EventCategory::Channel),
            "ACP server starting (WebSocket/framed mode)"
        );
        while let Some(line) = input_rx.recv().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            self.process_line(trimmed).await;
        }

        // Mark the socket gone before waiting so a same-principal reconnect
        // can adopt a live session that is still answering a tool approval.
        self.mark_disconnected();
        self.release_connection().await;

        Ok(())
    }

    async fn process_line(self: &Arc<Self>, trimmed: &str) {
        // First, peek at whether this is a response (has `result` or
        // `error`) to a request *we* sent. Inbound requests/notifications
        // fall through to the JsonRpcRequest path.
        if let Ok(value) = serde_json::from_str::<Value>(trimmed)
            && value.is_object()
            && (value.get("result").is_some() || value.get("error").is_some())
            && let Some(id) = value.get("id")
        {
            let id_str = id
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| id.to_string());
            let result = value.get("result").cloned();
            let error: Option<JsonRpcError> = value
                .get("error")
                .and_then(|e| serde_json::from_value(e.clone()).ok());
            self.rpc.dispatch_response(&id_str, result, error);
            return;
        }

        match serde_json::from_str::<JsonRpcRequest>(trimmed) {
            Ok(request) => {
                if request.jsonrpc != "2.0" {
                    if let Some(id) = request.id {
                        self.write_error(id, INVALID_REQUEST, "Invalid JSON-RPC version")
                            .await;
                    }
                    return;
                }
                let session_id = request
                    .params
                    .get("sessionId")
                    .or_else(|| request.params.get("session_id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let accepted = self.accept_gateway_request(session_id);
                ::zeroclaw_spawn::spawn!(async move {
                    accepted.server.handle_request(request).await;
                });
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_category(::zeroclaw_log::EventCategory::Channel)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "Failed to parse JSON-RPC request"
                );
                self.write_error(Value::Null, PARSE_ERROR, &format!("Parse error: {e}"))
                    .await;
            }
        }
    }

    async fn handle_request(&self, request: JsonRpcRequest) {
        let id = request.id.clone().unwrap_or(Value::Null);
        let is_notification = request.id.is_none();

        let result = match request.method.as_str() {
            "initialize" => self.handle_initialize(&request.params),
            "session/new" => self.handle_session_new(&request.params).await,
            "session/load" => self.handle_session_load(&request.params).await,
            "session/resume" => self.handle_session_resume(&request.params).await,
            "session/close" => self.handle_session_close(&request.params).await,
            "session/prompt" => self.handle_session_prompt(&request.params, &id).await,
            "session/stop" => self.handle_session_stop(&request.params).await,
            "session/cancel" => self.handle_session_cancel(&request.params).await,
            "session/event" | "session/update" => self.handle_session_event(&request.params).await,
            "_zeroclaw/session/steer" => self.handle_session_steer(&request.params).await,
            "_zeroclaw/session/rename" => self.handle_session_rename(&request.params).await,
            "_zeroclaw/session/list" => self.handle_session_list().await,
            _ => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_category(::zeroclaw_log::EventCategory::Channel)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"method": request.method})),
                    "ACP method not found"
                );
                Err(RpcError {
                    code: METHOD_NOT_FOUND,
                    message: format!("Method not found: {}", request.method),
                    data: None,
                })
            }
        };

        let mut result = result;
        if matches!(request.method.as_str(), "session/new" | "session/resume")
            && let Ok(value) = &mut result
            // `session/new` names the session in its result, resume in its params.
            && let Some(session_id) = value
                .get("sessionId")
                .or_else(|| request.params.get("sessionId"))
                .or_else(|| request.params.get("session_id"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        {
            self.stamp_operator_route(&session_id, value).await;
        }

        // Only send response for requests (with id), not notifications
        if !is_notification {
            match result {
                Ok(value) => self.write_result(id, value).await,
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_category(::zeroclaw_log::EventCategory::Channel)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "method": request.method,
                                "error_code": e.code,
                                "error": e.diagnostic(),
                            })),
                        "ACP request failed"
                    );
                    self.write_error_with_data(id, e.code, &e.message, e.wire_data())
                        .await;
                }
            }
        }
    }

    // ── Method handlers ──────────────────────────────────────────

    fn handle_initialize(&self, params: &Value) -> RpcResult {
        // ACP negotiation returns the latest supported version when the
        // client's requested version is unavailable. This server supports v1.
        let elicitation = params
            .get("clientCapabilities")
            .and_then(|c| c.get("elicitation"));
        self.set_client_elicitation_capabilities(ElicitationCapabilities::from_value(elicitation));

        let config = self.config_snapshot();
        // Advertise the model a new session on this connection would use by
        // default — the default session agent's model — falling back to the
        // install-wide first configured model when no default agent can be
        // inferred (e.g. agent-less onboarding configs).
        let default_model = match self.default_session_agent_alias(&config) {
            Some(alias) => Self::alias_if_dispatchable(&config, &alias)
                .and_then(|alias| config.resolved_model_provider_for_agent(&alias))
                .and_then(|(_, _, entry)| {
                    entry
                        .model
                        .as_deref()
                        .map(str::trim)
                        .filter(|model| !model.is_empty())
                        .map(ToString::to_string)
                }),
            None => config.resolve_default_model(),
        };

        let mut zeroclaw_meta = serde_json::json!({
            "maxSessions": self.acp_config.max_sessions,
            "sessionTimeoutSecs": self.acp_config.session_timeout_secs,
        });
        if let Some(model) = default_model {
            zeroclaw_meta["defaultModel"] = serde_json::json!(model);
        }

        let session_capabilities = if self.store.is_some() {
            serde_json::json!({ "resume": {}, "close": {} })
        } else {
            serde_json::json!({})
        };

        Ok(serde_json::json!({
            "protocolVersion": ACP_PROTOCOL_VERSION,
            "agentCapabilities": {
                "loadSession": self.store.is_some(),
                "promptCapabilities": {
                    "image": false,
                    "audio": false,
                    "embeddedContext": true,
                },
                "mcpCapabilities": {
                    "http": false,
                    "sse": false,
                },
                "sessionCapabilities": session_capabilities,
            },
            "agentInfo": {
                "name": "zeroclaw-acp",
                "title": "ZeroClaw ACP",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "authMethods": [],
            "_meta": {
                "zeroclaw": zeroclaw_meta,
            }
        }))
    }

    /// True when `alias` names a configured agent that can dispatch a turn.
    fn alias_if_dispatchable(config: &Config, alias: &str) -> Option<String> {
        if alias.trim().is_empty() {
            return None;
        }
        config
            .agent(alias)
            .filter(|agent| agent.is_dispatchable())
            .map(|_| alias.to_string())
    }

    /// Shared validation for explicit `agentAlias`, process/connection
    /// defaults, config defaults, and sole-agent auto-select.
    fn validate_dispatchable_agent_alias(
        config: &Config,
        agent_alias: &str,
    ) -> Result<(), RpcError> {
        match config.agent(agent_alias) {
            None => Err(RpcError {
                code: INVALID_PARAMS,
                message: format!(
                    "Unknown agent `{agent_alias}` — no [agents.{agent_alias}] entry configured"
                ),
                data: None,
            }),
            Some(agent) if !agent.is_dispatchable() => Err(RpcError {
                code: INVALID_PARAMS,
                message: format!("Agent `{agent_alias}` is not enabled for dispatch"),
                data: None,
            }),
            Some(_) => Ok(()),
        }
    }

    fn agent_admission_error(
        error: zeroclaw_runtime::live_config_authority::AgentAdmissionError,
    ) -> RpcError {
        let message = match error {
            zeroclaw_runtime::live_config_authority::AgentAdmissionError::Deleting { alias }
            | zeroclaw_runtime::live_config_authority::AgentAdmissionError::StaleGeneration {
                alias,
            } => format!("Agent `{alias}` changed while the session was being created"),
            zeroclaw_runtime::live_config_authority::AgentAdmissionError::GenerationClosing => {
                "Agent sessions are unavailable while the daemon reloads".to_string()
            }
        };
        RpcError {
            code: INVALID_PARAMS,
            message,
            data: None,
        }
    }

    /// Alias a new session on this connection would use when the client does
    /// not pass an explicit `agentAlias`: the connection-scoped default
    /// (`?agent=`), then `[acp].default_agent`, then the sole configured
    /// agent. `None` when no default can be inferred. Shared by
    /// `session/new`'s parameter fallback and the `initialize` defaultModel
    /// advertisement so the two cannot drift apart.
    fn default_session_agent_alias(&self, config: &Config) -> Option<String> {
        self.connection_default_agent
            .clone()
            .or_else(|| config.acp.default_agent.clone())
            .or_else(|| {
                let mut keys = config.agents.keys();
                if config.agents.len() == 1 {
                    keys.next().cloned()
                } else {
                    None
                }
            })
    }

    /// Restore alias precedence: persisted owner (when still dispatchable) →
    /// `[acp].default_agent` → sole configured agent → `"default"`.
    ///
    /// The process/connection default is intentionally omitted: restore accepts
    /// only a session ID and must not let launcher or transport input rebind a
    /// persisted workspace/history to a different agent.
    pub fn resolve_restore_agent_alias(config: &Config, persisted_agent_alias: &str) -> String {
        Self::alias_if_dispatchable(config, persisted_agent_alias)
            .or_else(|| {
                config
                    .acp
                    .default_agent
                    .as_ref()
                    .and_then(|alias| Self::alias_if_dispatchable(config, alias))
            })
            .or_else(|| {
                if config.agents.len() == 1 {
                    config
                        .agents
                        .keys()
                        .next()
                        .and_then(|alias| Self::alias_if_dispatchable(config, alias))
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "default".to_string())
    }

    async fn handle_session_new(&self, params: &Value) -> RpcResult {
        let (config, config_revision) = self.config_snapshot_with_revision();
        let session_policy = self.resolve_new_session_policy(params)?;

        // WebChat operator sessions surface a structured `NEEDS_ONBOARDING`
        // error before agent/alias resolution when no model is configured yet,
        // matching the dashboard's first-run quickstart redirect contract.
        if session_policy.interaction_surface == Some("webchat")
            && config
                .resolve_default_model()
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
        {
            return Err(RpcError {
                code: INVALID_PARAMS,
                message: zeroclaw_runtime::i18n::get_required_cli_string(
                    "channel-needs-quickstart-reply",
                ),
                data: Some(serde_json::json!({
                    "code": "NEEDS_ONBOARDING",
                    "error": "needs_onboarding",
                    "url": "/onboard",
                })),
            });
        }

        // Every ACP session is bound to an explicit agent alias.
        // Accept `agentAlias` (camelCase) or `agent_alias` / `agent`,
        // then the connection-scoped default (`?agent=`), then
        // `[acp].default_agent`. When all are absent and exactly one agent
        // is configured, auto-select it so single-agent setups work without
        // extra config.
        // NOTE: agent_alias MUST be resolved before workspace_dir so the
        // default fallback can use the per-agent workspace path instead of
        // the daemon process CWD.
        let agent_alias = params
            .get("agentAlias")
            .or_else(|| params.get("agent_alias"))
            .or_else(|| params.get("agent"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.default_session_agent_alias(&config))
            .ok_or_else(|| RpcError {
                code: INVALID_PARAMS,
                message: "session/new requires `agentAlias` (alias of a configured \
                          [agents.<alias>] entry)"
                    .to_string(),
                data: None,
            })?;
        if let Some(resolve) = &self.scoped_grants
            && (self.connection_default_agent.as_deref() != Some(&agent_alias)
                || !resolve().is_some_and(|g| g.may_use_agent(&agent_alias))
                || self.requested_session_cwd(params).is_some())
        {
            return Err(RpcError {
                code: FORBIDDEN,
                message:
                    "Scoped ACP session requires its authorized agent and configured workspace"
                        .into(),
                data: None,
            });
        }
        Self::validate_dispatchable_agent_alias(&config, &agent_alias)?;
        let admission = self
            .agent_lifecycle
            .reserve_admission(agent_alias.clone())
            .map_err(Self::agent_admission_error)?;
        let alias_generation = self.agent_lifecycle.alias_generation(&agent_alias);

        // Default workspace is the per-agent directory. An explicit
        // `cwd`/`workspaceDir`/`workspace_dir` is the session's file-access
        // boundary and is honored exactly as given — including a narrower
        // subdirectory under the install root. The ONE exception is a cwd that
        // resolves to the install root itself: clients such as Thunderbolt pass
        // `.` as a placeholder, which canonicalizes to the daemon's working
        // directory. Treating that lone placeholder as "no meaningful cwd" and
        // falling back to the per-agent workspace keeps uploads and the tool
        // sandbox out of the daemon root, without silently broadening any other
        // explicit path.
        //
        // Canonicalize the install root too: the explicit cwd goes through
        // `canonicalize`, so comparing it against a non-canonical install root
        // silently never matches whenever the path is symlinked or carries a
        // platform prefix (macOS `/var`->`/private/var`, Windows `\\?\`
        // verbatim). Both sides must be canonical for the equality to hold.
        //
        // An explicitly-provided cwd that cannot be resolved is a client error,
        // not a silent substitution: fail with INVALID_PARAMS. Only an absent
        // cwd falls back to the per-agent workspace.
        let install_root = std::fs::canonicalize(config.install_root_dir())
            .unwrap_or_else(|_| config.install_root_dir());
        let workspace_dir = match self.requested_session_cwd(params) {
            Some(requested) => {
                let canon = std::fs::canonicalize(&requested).map_err(|e| RpcError {
                    code: INVALID_PARAMS,
                    message: format!(
                        "cwd is not a usable directory ({}): {e}",
                        requested.display()
                    ),
                    data: None,
                })?;
                if canon == install_root {
                    config.agent_workspace_dir(&agent_alias)
                } else {
                    canon
                }
            }
            None => config.agent_workspace_dir(&agent_alias),
        }
        .to_string_lossy()
        .into_owned();

        let requested_id = Self::requested_webchat_session_id(params, session_policy)?;
        let client_chose_id = requested_id.is_some();
        let session_id = requested_id.unwrap_or_else(|| Uuid::new_v4().to_string());

        {
            let sessions = self.sessions.lock().await;
            let mut loading = self.loading_sessions.lock().await;
            if sessions.contains_key(&session_id)
                || loading.contains(&session_id)
                || self.session_owned_by_other(&session_id)
            {
                drop(loading);
                drop(sessions);
                return Err(RpcError {
                    code: INVALID_PARAMS,
                    message: format!("Session already active: {session_id}"),
                    data: self.operator_session_conflict_data(&session_id).await,
                });
            }
            if sessions.len() + loading.len() >= self.acp_config.max_sessions {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_category(::zeroclaw_log::EventCategory::Channel)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "active": sessions.len(),
                            "loading": loading.len(),
                            "max": self.acp_config.max_sessions,
                        })),
                    "ACP session/new rejected: session limit reached"
                );
                return Err(RpcError {
                    code: SESSION_LIMIT_REACHED,
                    message: format!(
                        "Maximum session limit reached ({})",
                        self.acp_config.max_sessions
                    ),
                    data: None,
                });
            }
            if !self.claim_session(&session_id) {
                drop(loading);
                drop(sessions);
                return Err(RpcError {
                    code: INVALID_PARAMS,
                    message: format!("Session already active: {session_id}"),
                    data: self.operator_session_conflict_data(&session_id).await,
                });
            }
            loading.insert(session_id.clone());
        }

        // Build agent from global config, with the session's cwd pinned as
        // the file/shell sandbox boundary. The agent's data directory
        // (identity, scheduled tasks) still lives under `config.data_dir`.
        // Standalone/IDE sessions keep the default policy (exclude_memory =
        // true, MCP opt-in per agent via `[agents.<alias>].acp_enable_mcp`).
        // WebChat sessions resolve `AcpSessionPolicy::webchat()` so they run
        // with configured long-term memory, MCP bundles, and external channels.
        // Runs without the sessions lock held (see above).
        let (mut agent, consolidation_memory) = match self
            .build_agent(
                &config,
                &agent_alias,
                std::path::Path::new(&workspace_dir),
                session_policy,
            )
            .await
        {
            Ok(agent) => agent,
            Err(e) => {
                self.release_loading_reservation(&session_id).await;
                let model_provider = config
                    .agent(&agent_alias)
                    .map(|a| a.model_provider.to_string())
                    .unwrap_or_default();
                let model = config
                    .model_provider_for_agent(&agent_alias)
                    .and_then(|mp| mp.model.clone())
                    .unwrap_or_default();
                let error = zeroclaw_runtime::security::scrub(
                    &zeroclaw_providers::sanitize_api_error(&e.to_string()),
                );
                ::zeroclaw_log::scope!(
                    session_key: session_id.as_str(),
                    agent_alias: agent_alias.as_str(),
                    model_provider: model_provider.as_str(),
                    model: model.as_str(),
                    channel: "acp",
                    => async {
                        ::zeroclaw_log::record!(
                            ERROR,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Fail,
                            )
                            .with_category(::zeroclaw_log::EventCategory::Channel)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "workspace_dir": workspace_dir,
                                "error": error.as_str(),
                            })),
                            "ACP session/new failed: agent init error"
                        );
                    }
                )
                .await;
                return Err(RpcError {
                    code: INTERNAL_ERROR,
                    message: format!("Failed to create agent: {error}"),
                    data: None,
                });
            }
        };

        // Wire an ACP back-channel so tools like `ask_user`,
        // `escalate_to_human`, and `reaction` can talk to the IDE/CLI client
        // for this session. Registered as `"acp"`; channel_name must match so
        // interactive tools default here instead of an arbitrary map entry.
        let acp_channel = Arc::new(AcpChannel::new(
            "acp",
            session_id.clone(),
            Arc::clone(&self.rpc),
            Duration::from_secs(self.acp_config.session_timeout_secs),
            self.client_elicitation_capabilities(),
        ));
        agent.set_channel_name("acp".to_string());
        agent.channel_handles().register_channel("acp", acp_channel);
        self.apply_session_policy_to_agent(
            &config,
            &agent_alias,
            &mut agent,
            &session_id,
            session_policy,
        );

        // Persist before publishing the session, so a failed write never
        // leaves a live-but-unpersisted session; release the reservation on
        // failure. The slot stays accounted for (still in `loading`) until the
        // insert below.
        if let Some(store) = &self.store {
            let store = store.clone();
            let sid = session_id.clone();
            let alias = agent_alias.clone();
            let wsd = workspace_dir.clone();
            let surface = session_policy.interaction_surface;
            let principal = self.principal_id.clone();
            // Standalone/operator sessions carry NULL owner; scoped gateway
            // sessions stamp their authenticated principal_id (RFC 7141 F2).
            let created = tokio::task::spawn_blocking(move || {
                store.create_session_with_interaction_surface(
                    &sid,
                    &alias,
                    &wsd,
                    surface,
                    principal.as_deref(),
                )
            })
            .await;
            let error = match created {
                Ok(Ok(_)) => None,
                Ok(Err(e))
                    if client_chose_id
                        && e.is::<zeroclaw_infra::acp_session_store::AcpSessionIdConflict>() =>
                {
                    Some(RpcError {
                        code: INVALID_PARAMS,
                        message: "Requested WebChat session ID is unavailable".into(),
                        data: None,
                    })
                }
                Ok(Err(e)) => Some(RpcError {
                    code: INTERNAL_ERROR,
                    message: format!("Failed to persist session: {e}"),
                    data: None,
                }),
                Err(join) => Some(RpcError {
                    code: INTERNAL_ERROR,
                    message: format!("Failed to persist session: {join}"),
                    data: None,
                }),
            };
            if let Some(error) = error {
                self.release_loading_reservation(&session_id).await;
                return Err(error);
            }
        }

        let lifecycle_lease = match admission.publish() {
            Ok(lease) => lease,
            Err(error) => {
                self.release_loading_reservation(&session_id).await;
                if let Some(store) = &self.store {
                    let store = Arc::clone(store);
                    let sid = session_id.clone();
                    let _ = tokio::task::spawn_blocking(move || store.delete_session(&sid)).await;
                }
                return Err(Self::agent_admission_error(error));
            }
        };
        let now = Instant::now();
        // Atomically insert and release the reservation.
        {
            let mut sessions = self.sessions.lock().await;
            let mut loading = self.loading_sessions.lock().await;
            loading.remove(&session_id);
            sessions.insert(
                session_id.clone(),
                LiveSession::new(
                    agent_alias.clone(),
                    Session {
                        agent,
                        consolidation_memory,
                        _lifecycle_lease: lifecycle_lease,
                        config_revision,
                        alias_generation,
                        last_active: now,
                        model_provider: config
                            .agent(&agent_alias)
                            .map(|a| a.model_provider.to_string())
                            .unwrap_or_default(),
                        model: config
                            .model_provider_for_agent(&agent_alias)
                            .and_then(|mp| mp.model.clone())
                            .unwrap_or_default(),
                        workspace_dir: workspace_dir.clone(),
                        pending_transcript: PendingTranscript::default(),
                        plan_write_failure_notified: false,
                    },
                ),
            );
        }

        let mp = config
            .agent(&agent_alias)
            .map(|a| a.model_provider.to_string())
            .unwrap_or_default();
        let model_name = config
            .model_provider_for_agent(&agent_alias)
            .and_then(|mp| mp.model.clone())
            .unwrap_or_default();
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Start)
                .with_category(::zeroclaw_log::EventCategory::Channel)
                .with_outcome(::zeroclaw_log::EventOutcome::Success)
                .with_attrs(::serde_json::json!({
                    "session_id": session_id,
                    "workspace_dir": workspace_dir,
                    "agent_alias": agent_alias,
                    "model_provider": mp,
                    "model": model_name,
                })),
            "ACP session created"
        );

        Ok(serde_json::json!({
            "sessionId": session_id,
            "workspaceDir": workspace_dir,
        }))
    }

    async fn handle_session_list(&self) -> RpcResult {
        let store = self.store.clone().ok_or_else(|| RpcError {
            code: INTERNAL_ERROR,
            message: "ACP session storage is unavailable".into(),
            data: None,
        })?;
        let principal = self.principal_id.clone();
        let rows =
            tokio::task::spawn_blocking(move || store.list_sessions_owned(principal.as_deref()))
                .await;
        let Ok(Ok(rows)) = rows else {
            return Err(RpcError {
                code: INTERNAL_ERROR,
                message: "Failed to list ACP sessions".into(),
                data: None,
            });
        };
        let sessions: Vec<_> = rows
            .into_iter()
            .filter(|(s, _)| {
                self.scoped_grants.is_none()
                    || self.connection_default_agent.as_deref() == Some(s.agent_alias.as_str())
            })
            .map(|(session, name)| {
                serde_json::json!({
                    "sessionId": session.session_uuid,
                    "name": name,
                    "agentAlias": session.agent_alias,
                    "workspaceDir": session.workspace_dir,
                    "messageCount": session.message_count,
                    "createdAt": session.created_at,
                    "lastActivity": session.last_activity,
                })
            })
            .collect();
        Ok(serde_json::json!({"sessions": sessions}))
    }

    async fn handle_session_rename(&self, params: &Value) -> RpcResult {
        let session_id = params["sessionId"].as_str().filter(|id| !id.is_empty());
        let name = params["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let (Some(session_id), Some(name)) = (session_id, name) else {
            return Err(RpcError {
                code: INVALID_PARAMS,
                message: "Non-empty sessionId and name are required".into(),
                data: None,
            });
        };
        use zeroclaw_api::session_keys::MAX_SESSION_NAME_CHARS;
        if name.chars().count() > MAX_SESSION_NAME_CHARS {
            return Err(RpcError {
                code: INVALID_PARAMS,
                message: format!("session name exceeds {MAX_SESSION_NAME_CHARS} characters"),
                data: None,
            });
        }
        let store = self.store.clone().ok_or_else(|| RpcError {
            code: INTERNAL_ERROR,
            message: "ACP session storage is unavailable".into(),
            data: None,
        })?;
        let id = session_id.to_owned();
        if self.scoped_grants.is_some() {
            self.load_session_for_restore(&store, session_id)?;
        }
        let persisted_name = name.to_owned();
        let principal = self.principal_id.clone();
        let result = tokio::task::spawn_blocking(move || {
            store.rename_session_authorized(&id, &persisted_name, principal.as_deref(), |_| Ok(()))
        })
        .await;
        match result {
            Ok(Ok(true)) => Ok(serde_json::json!({"sessionId": session_id, "name": name})),
            Ok(Ok(false)) => Err(RpcError {
                code: FORBIDDEN,
                message: "Session cannot be renamed".into(),
                data: None,
            }),
            _ => Err(RpcError {
                code: INTERNAL_ERROR,
                message: "Failed to rename ACP session".into(),
                data: None,
            }),
        }
    }

    fn load_session_for_restore(
        &self,
        store: &AcpSessionStore,
        session_id: &str,
    ) -> Result<Box<AcpSessionData>, RpcError> {
        match store.load_session_for_restore_owned(session_id, self.principal_id.as_deref()) {
            Ok(Some(AcpSessionRestore::Restorable(data)))
                if self.scoped_grants.is_none()
                    || self.connection_default_agent.as_deref()
                        == Some(data.agent_alias.as_str()) =>
            {
                Ok(data)
            }
            Ok(Some(AcpSessionRestore::Restorable(_))) => Err(RpcError {
                code: FORBIDDEN,
                message: "Session agent is outside this connection".into(),
                data: None,
            }),
            Ok(Some(AcpSessionRestore::Missing)) => Err(RpcError {
                code: SESSION_NOT_FOUND,
                message: format!("Session not found: {session_id}"),
                data: None,
            }),
            Ok(None) | Ok(Some(AcpSessionRestore::Killed)) => Err(RpcError {
                code: FORBIDDEN,
                message: format!("Session cannot be restored: {session_id}"),
                data: None,
            }),
            Err(error) => Err(RpcError {
                code: INTERNAL_ERROR,
                message: format!("Failed to load session: {error}"),
                data: None,
            }),
        }
    }

    async fn handle_session_load(&self, params: &Value) -> RpcResult {
        let session_id = params
            .get("sessionId")
            .or_else(|| params.get("session_id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| RpcError {
                code: INVALID_PARAMS,
                message: "Missing required parameter: sessionId".to_string(),
                data: None,
            })?
            .to_string();

        let store = self.store.as_ref().ok_or_else(|| RpcError {
            code: SESSION_NOT_FOUND,
            message: format!("Session not found: {session_id}"),
            data: None,
        })?;

        // Authorize before the live-owner check so another principal cannot
        // learn that a session is active.
        self.load_session_for_restore(store, &session_id)?;

        // Wait out any in-flight prompt on this session before reading the store,
        // so a restore cannot seed a replacement agent from pre-append rows while
        // a terminal transcript is still being committed — including the window
        // after `session/close`/`session/stop` remove the live map entry (see
        // `session_gates`). Held across the store read and the map insert below.
        // Declared before the gate so it drops last: reclamation only succeeds
        // once the map is the sole owner of the entry.
        let mut restore_gate = self.restore_gate(&session_id);
        let finalize_gate = self.session_gate(&session_id);
        let _finalize_guard = finalize_gate.lock().await;

        // Atomically check and reserve the session slot
        {
            let sessions = self.sessions.lock().await;
            let mut loading = self.loading_sessions.lock().await;
            if sessions.len() + loading.len() >= self.acp_config.max_sessions {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_category(::zeroclaw_log::EventCategory::Channel)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "session_id": session_id,
                            "active": sessions.len(),
                            "loading": loading.len(),
                            "max": self.acp_config.max_sessions,
                        })),
                    "ACP session/load rejected: session limit reached"
                );
                return Err(RpcError {
                    code: SESSION_LIMIT_REACHED,
                    message: format!(
                        "Maximum session limit reached ({})",
                        self.acp_config.max_sessions
                    ),
                    data: None,
                });
            }
            if sessions.contains_key(&session_id)
                || loading.contains(&session_id)
                || !self.claim_session(&session_id)
            {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_category(::zeroclaw_log::EventCategory::Channel)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"session_id": session_id})),
                    "ACP session/load rejected: session already active"
                );
                drop(loading);
                drop(sessions);
                return Err(RpcError::active_restore(
                    &session_id,
                    self.operator_session_conflict_data(&session_id).await,
                ));
            }
            loading.insert(session_id.clone());
        }

        let data = self.load_session_for_restore(store, &session_id);

        // Every restore failure releases the reserved slot.
        let data = match data {
            Ok(d) => d,
            Err(e) => {
                self.release_loading_reservation(&session_id).await;
                return Err(e);
            }
        };

        let workspace_dir = std::path::PathBuf::from(&data.workspace_dir);
        let (config, config_revision) = self.config_snapshot_with_revision();

        // Restore the agent the session was created with — its alias is
        // persisted on the session row. Fall back to the operator-controlled
        // ACP default (or sole agent, or "default") only when the persisted
        // owner is missing or not dispatchable. `?agent=` is not consulted.
        let restore_alias = Self::resolve_restore_agent_alias(&config, &data.agent_alias);
        let admission = match self
            .agent_lifecycle
            .reserve_admission(restore_alias.clone())
        {
            Ok(admission) => admission,
            Err(error) => {
                self.release_loading_reservation(&session_id).await;
                return Err(Self::agent_admission_error(error));
            }
        };
        let alias_generation = self.agent_lifecycle.alias_generation(&restore_alias);

        // Restore runtime policy from persisted `interaction_surface` (e.g.
        // `"webchat"` restores memory, MCP bundles, and external channels;
        // absent/unrecognized surface preserves standalone/IDE defaults).
        let session_policy =
            self.resolve_restored_session_policy(data.interaction_surface.as_deref());
        let agent_result = self
            .build_agent(&config, &restore_alias, &workspace_dir, session_policy)
            .await
            .map_err(|e| RpcError {
                code: INTERNAL_ERROR,
                message: format!("Failed to create agent: {e}"),
                data: None,
            });

        let (mut agent, consolidation_memory) = match agent_result {
            Ok(a) => a,
            Err(e) => {
                self.release_loading_reservation(&session_id).await;
                return Err(e);
            }
        };

        // Repair an interrupted native-tool exchange left by a failed/cancelled
        // turn and drop the replay-only cancellation sentinel before seeding, on
        // the same typed-restore path `session/resume` uses. `stored_messages`
        // retains the original transcript (incl. sentinels and unrepaired rows)
        // for client replay below; `seed_pairs` is the single derived provider
        // view — every seed row carries the stored index it came from — so the
        // retained provider boundary maps back onto client replay after
        // cancellation filtering, unmatched-call repair, and trimming reshape
        // the seed.
        let (stored_messages, seed_pairs, repaired_tool_calls) =
            Self::sanitize_restored_history(data.messages);
        if repaired_tool_calls > 0 {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Delete)
                    .with_category(::zeroclaw_log::EventCategory::Channel)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "session_id": session_id,
                        "assistant_messages_repaired": repaired_tool_calls,
                    })),
                "ACP session/load repaired interrupted tool calls in restored transcript"
            );
        }
        let seed_messages: Vec<ConversationMessage> = seed_pairs
            .iter()
            .map(|(message, _)| message.clone())
            .collect();
        // Breadcrumb provenance is the store's canonical record alongside
        // the transcript, never inferred from message text. Set it BEFORE
        // seeding: seed-time trim reads the flag to decide whether a leading
        // synthetic marker counts as a real turn.
        agent.set_history_has_trim_breadcrumb(data.trim_breadcrumb);
        let restore_trim_event = agent.seed_conversation_history_with_event(seed_messages);
        let replay_from = Self::retained_replay_start(
            &seed_pairs,
            data.trim_breadcrumb,
            restore_trim_event.as_ref(),
            stored_messages.len(),
        );
        if restore_trim_event.is_some() {
            // Seed-time trim only fires when the restored history exceeded
            // the structured cap, so it dropped rows, not just relabeled
            // them. Mirror the terminal-path persistence contract
            // (`replace_transcript`) so the retained projection and
            // corrected breadcrumb are durable before the session goes
            // live; otherwise a later restart reloads the untruncated
            // transcript and resurrects the turns this trim just dropped.
            // A failure here must not let the session go live against a
            // store that still has the untrimmed prefix, so it fails the
            // restore instead of swallowing the error.
            if let Err(e) = Self::replace_transcript(
                self.store.clone(),
                session_id.clone(),
                Self::trimmed_transcript(agent.history(), &stored_messages[replay_from..]),
                agent.history_has_trim_breadcrumb(),
            )
            .await
            {
                self.release_loading_reservation(&session_id).await;
                return Err(RpcError {
                    code: INTERNAL_ERROR,
                    message: format!("Failed to persist restored history trim: {e}"),
                    data: None,
                });
            }
        }
        let acp_channel = Arc::new(AcpChannel::new(
            "acp",
            session_id.clone(),
            Arc::clone(&self.rpc),
            Duration::from_secs(self.acp_config.session_timeout_secs),
            self.client_elicitation_capabilities(),
        ));
        agent.set_channel_name("acp".to_string());
        agent.channel_handles().register_channel("acp", acp_channel);
        self.apply_session_policy_to_agent(
            &config,
            &restore_alias,
            &mut agent,
            &session_id,
            session_policy,
        );

        let lifecycle_lease = match admission.publish() {
            Ok(lease) => lease,
            Err(error) => {
                self.release_loading_reservation(&session_id).await;
                return Err(Self::agent_admission_error(error));
            }
        };
        let now = Instant::now();
        // The session is about to become live, so `session/close` owns the gate
        // from here on.
        restore_gate.disarm();
        // Atomically insert and release reservation
        {
            let mut sessions = self.sessions.lock().await;
            let mut loading = self.loading_sessions.lock().await;
            loading.remove(&session_id);
            sessions.insert(
                session_id.clone(),
                LiveSession::new(
                    restore_alias.clone(),
                    Session {
                        agent,
                        consolidation_memory,
                        _lifecycle_lease: lifecycle_lease,
                        config_revision,
                        alias_generation,
                        last_active: now,
                        model_provider: config
                            .agent(&restore_alias)
                            .map(|a| a.model_provider.to_string())
                            .unwrap_or_default(),
                        model: config
                            .model_provider_for_agent(&restore_alias)
                            .and_then(|mp| mp.model.clone())
                            .unwrap_or_default(),
                        workspace_dir: workspace_dir.to_string_lossy().into_owned(),
                        pending_transcript: PendingTranscript::default(),
                        plan_write_failure_notified: false,
                    },
                ),
            );
        }

        if let Some(event) = restore_trim_event
            && let Some(notification) = notification_for_turn_event(&session_id, &event)
        {
            self.write_notification(&notification).await;
        }

        // Replay exactly the stored rows the retained provider seed still
        // covers. Replaying the stored pre-trim rows would make the client
        // display context the restored agent has already discarded, and
        // skipping a scalar count of stored rows would drift from the seed
        // once unmatched-call repair removes rows the transcript keeps.
        // Cancellation events are not part of the seeded set, so they never
        // move the boundary; one that belongs to a dropped turn is dropped
        // from replay too, and each surviving one replays as the live
        // client-cancel update rather than a verbatim assistant message.
        let mut replayed_messages = 0;
        let mut tool_titles: HashMap<String, String> = HashMap::new();
        for (original_index, msg) in stored_messages.iter().enumerate() {
            if original_index < replay_from {
                continue;
            }
            replayed_messages += 1;
            if Self::is_cancellation_event(msg) {
                self.write_notification(&Self::turn_cancelled_notification(&session_id))
                    .await;
                continue;
            }
            for notification in
                history_notifications_for_message(&session_id, msg, &mut tool_titles)
            {
                self.write_notification(&notification).await;
            }
        }

        let mp = config
            .agent(&restore_alias)
            .map(|a| a.model_provider.to_string())
            .unwrap_or_default();
        let model_name = config
            .model_provider_for_agent(&restore_alias)
            .and_then(|mp| mp.model.clone())
            .unwrap_or_default();
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Start)
                .with_category(::zeroclaw_log::EventCategory::Channel)
                .with_outcome(::zeroclaw_log::EventOutcome::Success)
                .with_attrs(::serde_json::json!({
                    "session_id": session_id,
                    "message_count": replayed_messages,
                    "agent_alias": restore_alias,
                    "model_provider": mp,
                    "model": model_name,
                })),
            "ACP session loaded"
        );
        Ok(serde_json::json!({}))
    }

    async fn handle_session_resume(&self, params: &Value) -> RpcResult {
        let session_id = params
            .get("sessionId")
            .or_else(|| params.get("session_id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| RpcError {
                code: INVALID_PARAMS,
                message: "Missing required parameter: sessionId".to_string(),
                data: None,
            })?
            .to_string();

        let store = self.store.as_ref().ok_or_else(|| RpcError {
            code: SESSION_NOT_FOUND,
            message: format!("Session not found: {session_id}"),
            data: None,
        })?;

        // Authorize before the live-owner check so another principal cannot
        // learn that a session is active.
        self.load_session_for_restore(store, &session_id)?;

        // A second tab must see Retry even if the owner's prompt outlasts
        // the client's RPC timeout. Only a refusal can bypass finalization.
        if let Some(data) = self.operator_session_conflict_data(&session_id).await {
            return Err(RpcError::active_restore(&session_id, Some(data)));
        }

        // Wait out any in-flight prompt on this session before reading the store
        // (same finalization barrier as `session/load`; see `session_gates`).
        let mut restore_gate = self.restore_gate(&session_id);
        let finalize_gate = self.session_gate(&session_id);
        let _finalize_guard = finalize_gate.lock().await;

        // Atomically check and reserve the session slot
        {
            let sessions = self.sessions.lock().await;
            let mut loading = self.loading_sessions.lock().await;
            if sessions.len() + loading.len() >= self.acp_config.max_sessions {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_category(::zeroclaw_log::EventCategory::Channel)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "session_id": session_id,
                            "active": sessions.len(),
                            "loading": loading.len(),
                            "max": self.acp_config.max_sessions,
                        })),
                    "ACP session/resume rejected: session limit reached"
                );
                return Err(RpcError {
                    code: SESSION_LIMIT_REACHED,
                    message: format!(
                        "Maximum session limit reached ({})",
                        self.acp_config.max_sessions
                    ),
                    data: None,
                });
            }
            if sessions.contains_key(&session_id)
                || loading.contains(&session_id)
                || !self.claim_session(&session_id)
            {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_category(::zeroclaw_log::EventCategory::Channel)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"session_id": session_id})),
                    "ACP session/resume rejected: session already active"
                );
                drop(loading);
                drop(sessions);
                return Err(RpcError::active_restore(
                    &session_id,
                    self.operator_session_conflict_data(&session_id).await,
                ));
            }
            loading.insert(session_id.clone());
        }

        let data = self.load_session_for_restore(store, &session_id);

        // Every restore failure releases the reserved slot.
        let data = match data {
            Ok(d) => d,
            Err(e) => {
                self.release_loading_reservation(&session_id).await;
                return Err(e);
            }
        };

        let workspace_dir = std::path::PathBuf::from(&data.workspace_dir);
        let (config, config_revision) = self.config_snapshot_with_revision();

        // Restore the agent the session was created with — its alias is
        // persisted on the session row. Fall back to the operator-controlled
        // ACP default (or sole agent, or "default") only when the persisted
        // owner is missing or not dispatchable. `?agent=` is not consulted.
        let restore_alias = Self::resolve_restore_agent_alias(&config, &data.agent_alias);
        let admission = match self
            .agent_lifecycle
            .reserve_admission(restore_alias.clone())
        {
            Ok(admission) => admission,
            Err(error) => {
                self.release_loading_reservation(&session_id).await;
                return Err(Self::agent_admission_error(error));
            }
        };
        let alias_generation = self.agent_lifecycle.alias_generation(&restore_alias);

        // Restore runtime policy from persisted `interaction_surface` (e.g.
        // `"webchat"` restores memory, MCP bundles, and external channels;
        // absent/unrecognized surface preserves standalone/IDE defaults).
        let session_policy =
            self.resolve_restored_session_policy(data.interaction_surface.as_deref());
        let agent_result = self
            .build_agent(&config, &restore_alias, &workspace_dir, session_policy)
            .await
            .map_err(|e| RpcError {
                code: INTERNAL_ERROR,
                message: format!("Failed to create agent: {e}"),
                data: None,
            });

        let (mut agent, consolidation_memory) = match agent_result {
            Ok(a) => a,
            Err(e) => {
                self.release_loading_reservation(&session_id).await;
                return Err(e);
            }
        };

        // `session/resume` seeds provider history but emits no client replay, so
        // it needs the same typed sanitization `session/load` applies: repair an
        // interrupted native-tool exchange and drop the replay-only cancellation
        // sentinel, otherwise the next native-provider prompt would receive the
        // unmatched tool call / re-entered cancellation the repair prevents.
        let message_count = data.messages.len();
        let (stored_messages, seed_pairs, repaired_tool_calls) =
            Self::sanitize_restored_history(data.messages);
        let seed_messages: Vec<ConversationMessage> = seed_pairs
            .iter()
            .map(|(message, _)| message.clone())
            .collect();
        if repaired_tool_calls > 0 {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Delete)
                    .with_category(::zeroclaw_log::EventCategory::Channel)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "session_id": session_id,
                        "assistant_messages_repaired": repaired_tool_calls,
                    })),
                "ACP session/resume repaired interrupted tool calls in restored transcript"
            );
        }
        // Breadcrumb provenance is the store's canonical record alongside
        // the transcript, never inferred from message text. Set it BEFORE
        // seeding: seed-time trim reads the flag.
        agent.set_history_has_trim_breadcrumb(data.trim_breadcrumb);
        let restore_trim_event = agent.seed_conversation_history_with_event(seed_messages);
        let replay_from = Self::retained_replay_start(
            &seed_pairs,
            data.trim_breadcrumb,
            restore_trim_event.as_ref(),
            stored_messages.len(),
        );
        if restore_trim_event.is_some() {
            // See the matching `session/load` comment above: seed-time trim
            // must be persisted back the same way the terminal path does, or
            // the retained projection and corrected breadcrumb only ever
            // live in the process's memory and a restart resurrects the
            // turns this trim just dropped. A failure here must not let the
            // session go live against a store that still has the untrimmed
            // prefix, so it fails the restore instead of swallowing the
            // error.
            if let Err(e) = Self::replace_transcript(
                self.store.clone(),
                session_id.clone(),
                Self::trimmed_transcript(agent.history(), &stored_messages[replay_from..]),
                agent.history_has_trim_breadcrumb(),
            )
            .await
            {
                self.release_loading_reservation(&session_id).await;
                return Err(RpcError {
                    code: INTERNAL_ERROR,
                    message: format!("Failed to persist restored history trim: {e}"),
                    data: None,
                });
            }
        }

        let acp_channel = Arc::new(AcpChannel::new(
            "acp",
            session_id.clone(),
            Arc::clone(&self.rpc),
            Duration::from_secs(self.acp_config.session_timeout_secs),
            self.client_elicitation_capabilities(),
        ));
        agent.set_channel_name("acp".to_string());
        agent.channel_handles().register_channel("acp", acp_channel);
        self.apply_session_policy_to_agent(
            &config,
            &restore_alias,
            &mut agent,
            &session_id,
            session_policy,
        );

        let lifecycle_lease = match admission.publish() {
            Ok(lease) => lease,
            Err(error) => {
                self.release_loading_reservation(&session_id).await;
                return Err(Self::agent_admission_error(error));
            }
        };
        let now = Instant::now();
        // The session is about to become live, so `session/close` owns the gate
        // from here on.
        restore_gate.disarm();
        // Atomically insert and release reservation
        {
            let mut sessions = self.sessions.lock().await;
            let mut loading = self.loading_sessions.lock().await;
            loading.remove(&session_id);
            sessions.insert(
                session_id.clone(),
                LiveSession::new(
                    restore_alias.clone(),
                    Session {
                        agent,
                        consolidation_memory,
                        _lifecycle_lease: lifecycle_lease,
                        config_revision,
                        alias_generation,
                        last_active: now,
                        model_provider: config
                            .agent(&restore_alias)
                            .map(|a| a.model_provider.to_string())
                            .unwrap_or_default(),
                        model: config
                            .model_provider_for_agent(&restore_alias)
                            .and_then(|mp| mp.model.clone())
                            .unwrap_or_default(),
                        workspace_dir: workspace_dir.to_string_lossy().into_owned(),
                        pending_transcript: PendingTranscript::default(),
                        plan_write_failure_notified: false,
                    },
                ),
            );
        }

        if let Some(event) = restore_trim_event
            && let Some(notification) = notification_for_turn_event(&session_id, &event)
        {
            self.write_notification(&notification).await;
        }

        let mp = config
            .agent(&restore_alias)
            .map(|a| a.model_provider.to_string())
            .unwrap_or_default();
        let model_name = config
            .model_provider_for_agent(&restore_alias)
            .and_then(|mp| mp.model.clone())
            .unwrap_or_default();

        // Replay the durable TodoWrite plan so the resuming client's tracker
        // repopulates without a model round-trip. Durability is best-effort,
        // but storage failure is observable instead of being flattened into
        // the same shape as "no saved plan".
        match load_plan_from_acp_store(Arc::clone(store), session_id.clone()).await {
            Ok(entries) if !entries.is_empty() => {
                if let Some(notification) =
                    notification_for_turn_event(&session_id, &TurnEvent::Plan { entries })
                {
                    self.write_notification(&notification).await;
                }
            }
            Ok(_) => {}
            Err(failure) => {
                log_plan_persistence_failure(&session_id, &failure);
                let notification = plan_persistence_notification(&session_id, failure.operation);
                self.write_notification(&notification).await;
            }
        }

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Start)
                .with_category(::zeroclaw_log::EventCategory::Channel)
                .with_outcome(::zeroclaw_log::EventOutcome::Success)
                .with_attrs(::serde_json::json!({
                    "session_id": session_id,
                    "agent_alias": restore_alias,
                    "model_provider": mp,
                    "model": model_name,
                })),
            "ACP session resumed"
        );
        if session_policy.interaction_surface == Some("webchat") {
            Ok(serde_json::json!({ "messageCount": message_count }))
        } else {
            Ok(serde_json::json!({}))
        }
    }
    async fn handle_session_close(&self, params: &Value) -> RpcResult {
        let session_id = params
            .get("sessionId")
            .or_else(|| params.get("session_id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| RpcError {
                code: INVALID_PARAMS,
                message: "Missing required parameter: sessionId".to_string(),
                data: None,
            })?;

        // Fire the cancel token for any in-flight turn before acquiring the session lock.
        let token = self
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops")
            .get(session_id)
            .cloned();
        if let Some(token) = token {
            token.cancel();
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Channel)
                    .with_attrs(::serde_json::json!({"session_id": session_id})),
                "ACP session/close: cancelled active turn"
            );
        }

        // Join the session's lifecycle guard before removing the map entry, so
        // close participates in the same coordination the prompt used at
        // admission: a `session/prompt` holds this gate from admission through
        // its terminal transcript commit — including the scheduling window
        // after the handler validated and spawned its turn task but before
        // that task first acquires the session lock. Without this, close could
        // remove the entry and acquire the still-free session lock, return,
        // and only then let the parked task run and append its terminal
        // outcome. With it, close parks on the gate while the prompt
        // revalidates (the entry is still present), runs under the token
        // cancelled above, and commits its terminal transcript before the gate
        // frees. Same ordering `session/load`/`session/resume` already use.
        let finalize_gate = self.session_gate(session_id);
        let finalize_guard = finalize_gate.lock().await;

        let session_arc = {
            let mut sessions = self.sessions.lock().await;
            match sessions.remove(session_id) {
                Some(arc) => arc,
                None => {
                    // `session_gate` created the entry on a miss, so release it
                    // the same way a rejected restore does. Both owners we
                    // added (guard + Arc clone) must be gone before reclaim.
                    drop(finalize_guard);
                    drop(finalize_gate);
                    self.reclaim_session_gate(session_id);
                    return Err(RpcError {
                        code: SESSION_NOT_FOUND,
                        message: format!("Session not found: {session_id}"),
                        data: None,
                    });
                }
            }
        };

        // Wait for any in-flight turn to finish (the cancel token may have already stopped it).
        let session = session_arc.session.lock().await;
        let agent_alias = session_arc.agent_alias.to_string();
        let model_provider = session.model_provider.clone();
        let model = session.model.clone();
        self.unregister_session_channel_if_owned(session_id, &session.agent);
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Complete)
                .with_category(::zeroclaw_log::EventCategory::Channel)
                .with_outcome(::zeroclaw_log::EventOutcome::Success)
                .with_attrs(::serde_json::json!({
                    "session_id": session_id,
                    "agent_alias": agent_alias,
                    "model_provider": model_provider,
                    "model": model,
                })),
            "ACP session closed"
        );

        drop(session);
        // Release the exclusive lease before unlocking the finalization gate.
        // `claim_session` is reentrant for this connection, so a waiting
        // `session/load` could otherwise restore, reuse the claim, and then
        // lose it when close finally released. Another connection could then
        // restore the same session while this one still holds it live.
        #[cfg(test)]
        self.lifecycle.wait_claim_release_barrier().await;
        self.release_session_claim(session_id);
        // Both owners we added (guard + Arc clone) must be gone before
        // reclamation: `reclaim_session_gate` only removes entries the map
        // solely owns.
        drop(finalize_guard);
        drop(finalize_gate);
        self.reclaim_session_gate(session_id);
        Ok(serde_json::json!({}))
    }

    fn requested_session_cwd(&self, params: &Value) -> Option<PathBuf> {
        params
            .get("cwd")
            .or_else(|| params.get("workspaceDir"))
            .or_else(|| params.get("workspace_dir"))
            .and_then(|v| v.as_str())
            .map(PathBuf::from)
    }

    fn requested_webchat_session_id(
        params: &Value,
        policy: AcpSessionPolicy,
    ) -> Result<Option<String>, RpcError> {
        let requested = params
            .get("_meta")
            .and_then(|meta| meta.get("zeroclaw"))
            .and_then(|meta| meta.get("sessionId"))
            .and_then(Value::as_str);
        let Some(requested) = requested else {
            return Ok(None);
        };
        if policy.interaction_surface != Some("webchat") {
            return Err(RpcError {
                code: INVALID_PARAMS,
                message: "Client-selected session ids require interactionSurface=webchat".into(),
                data: None,
            });
        }
        let uuid = Uuid::parse_str(requested).map_err(|_| RpcError {
            code: INVALID_PARAMS,
            message: "WebChat sessionId must be a UUID".into(),
            data: None,
        })?;
        Ok(Some(uuid.to_string()))
    }

    async fn handle_session_prompt(&self, params: &Value, _request_id: &Value) -> RpcResult {
        self.run_prompt(params, tokio_util::sync::CancellationToken::new())
            .await
    }

    /// Whether this socket has already admitted the session for this principal and agent.
    pub async fn has_gateway_session(&self, id: &str) -> bool {
        self.sessions.lock().await.contains_key(id)
    }

    /// Count a request before spawning its task so disconnect cannot release
    /// the session out from under an accepted turn.
    pub fn accept_gateway_request(self: &Arc<Self>, session_id: &str) -> AcceptedAcpRequest {
        self.inflight_requests.send_modify(|active| {
            *active.entry(session_id.to_owned()).or_default() += 1;
        });
        AcceptedAcpRequest {
            server: Arc::clone(self),
            session_id: session_id.to_owned(),
        }
    }

    /// Record that this connection's socket is gone. Same-principal reconnect
    /// uses this to adopt a live session without waiting for the prompt gate.
    pub fn mark_disconnected(&self) {
        self.connection_live.store(false, Ordering::SeqCst);
    }

    /// Publish this `Arc` so later reconnects can find the connection that
    /// currently holds a live session.
    pub fn arm_live_holder(self: &Arc<Self>) {
        let _ = self.holder_self.set(Arc::downgrade(self));
    }

    /// Attach this connection to a live session owned by a disconnected
    /// same-principal peer. Copies the existing agent instead of restoring a
    /// second one, and does not wait for the finalization gate the in-flight
    /// prompt still holds.
    pub async fn try_adopt_disconnected_session(
        self: &Arc<Self>,
        origin: &Arc<AcpServer>,
        session_id: &str,
    ) -> Option<Value> {
        if !self.adopted_session_is_authorized(origin, session_id).await {
            return None;
        }
        if self.sessions.lock().await.contains_key(session_id) {
            return Some(serde_json::json!({}));
        }
        let holder = self.disconnected_session_holder(origin, session_id)?;
        if Arc::ptr_eq(self, &holder)
            || self.principal_id != holder.principal_id
            || holder.connection_live.load(Ordering::SeqCst)
            || !Arc::ptr_eq(&self.lifecycle, &holder.lifecycle)
        {
            return None;
        }
        {
            let sessions = self.sessions.lock().await;
            let loading = self.loading_sessions.lock().await;
            if sessions.len() + loading.len() >= self.acp_config.max_sessions {
                return None;
            }
        }
        // Serialize the handoff with release_connection using the holder's
        // map, without waiting for the running prompt's gate or session lock.
        let session_arc = {
            let sessions = holder.sessions.lock().await;
            let live = sessions.get(session_id)?;
            if !self.transfer_session_claim(session_id, holder.owner_id) {
                return None;
            }
            Arc::clone(live)
        };
        self.sessions
            .lock()
            .await
            .insert(session_id.to_string(), Arc::clone(&session_arc));
        self.remember_live_holder(session_id);
        self.follow_adopted_inflight(&holder, session_id);
        self.bind_adopted_session_channel(session_id, session_arc)
            .await;
        Some(serde_json::json!({}))
    }

    /// Write a JSON-RPC result on this connection's ordered outbound queue.
    /// Gateway adoption uses this so a `session/load` reply cannot overtake
    /// history notifications already queued on the same writer.
    pub async fn write_rpc_result(&self, id: Value, result: Value) {
        self.write_result(id, result).await;
    }

    /// Replay the saved conversation that a normal `session/load` would send.
    /// Adoption reuses the live agent, so this writes history without restoring
    /// a second one or waiting for the in-flight prompt gate.
    pub async fn replay_loaded_session_history(&self, session_id: &str) {
        let Some(store) = self.store.as_ref() else {
            return;
        };
        let Ok(data) = self.load_session_for_restore(store, session_id) else {
            return;
        };
        let (stored_messages, _, _) = Self::sanitize_restored_history(data.messages);
        let mut tool_titles: HashMap<String, String> = HashMap::new();
        for msg in &stored_messages {
            if Self::is_cancellation_event(msg) {
                self.write_notification(&Self::turn_cancelled_notification(session_id))
                    .await;
                continue;
            }
            for notification in history_notifications_for_message(session_id, msg, &mut tool_titles)
            {
                self.write_notification(&notification).await;
            }
        }
    }

    async fn adopted_session_is_authorized(
        &self,
        origin: &Arc<AcpServer>,
        session_id: &str,
    ) -> bool {
        if let Some(store) = self.store.as_ref() {
            return match self.load_session_for_restore(store, session_id) {
                Ok(data) => self.scoped_grants.as_ref().is_none_or(|resolve| {
                    resolve().is_some_and(|grants| grants.may_use_agent(&data.agent_alias))
                }),
                Err(_) => false,
            };
        }
        if self.scoped_grants.is_none() {
            return true;
        }
        let Some(agent_alias) = self.live_session_agent_alias(origin, session_id).await else {
            return false;
        };
        self.connection_default_agent.as_deref() == Some(agent_alias.as_ref())
            && self.scoped_grants.as_ref().is_none_or(|resolve| {
                resolve().is_some_and(|grants| grants.may_use_agent(&agent_alias))
            })
    }

    fn disconnected_session_holder(
        &self,
        origin: &Arc<AcpServer>,
        session_id: &str,
    ) -> Option<Arc<AcpServer>> {
        self.live_holder(session_id)
            .or_else(|| Some(Arc::clone(origin)))
    }

    fn live_holder(&self, session_id: &str) -> Option<Arc<AcpServer>> {
        let holders = self.lifecycle.live_holders.lock().expect(
            "live_holders lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops",
        );
        holders.get(session_id).and_then(Weak::upgrade)
    }

    async fn live_session_agent_alias(
        &self,
        origin: &Arc<AcpServer>,
        session_id: &str,
    ) -> Option<Arc<str>> {
        let holder = self
            .disconnected_session_holder(origin, session_id)
            .unwrap_or_else(|| Arc::clone(origin));
        holder
            .sessions
            .lock()
            .await
            .get(session_id)
            .map(|live| Arc::clone(&live.agent_alias))
    }

    fn remember_live_holder(&self, session_id: &str) {
        let Some(holder) = self.holder_self.get().cloned() else {
            return;
        };
        self.lifecycle
            .live_holders
            .lock()
            .expect(
                "live_holders lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops",
            )
            .insert(session_id.to_string(), holder);
    }

    fn forget_live_holder(&self, session_id: &str) {
        let mut holders = self.lifecycle.live_holders.lock().expect(
            "live_holders lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops",
        );
        match holders.get(session_id).and_then(Weak::upgrade) {
            Some(holder) if holder.owner_id != self.owner_id => {}
            Some(_) | None => {
                holders.remove(session_id);
            }
        }
    }

    fn follow_adopted_inflight(self: &Arc<Self>, holder: &Arc<AcpServer>, session_id: &str) {
        let mut requests = holder.inflight_requests.subscribe();
        if !requests.borrow().contains_key(session_id) {
            return;
        }
        let accepted = self.accept_gateway_request(session_id);
        zeroclaw_spawn::spawn!(async move {
            // A second disconnect must keep this session available for another
            // handoff only while its own request is still running.
            let _ = requests
                .wait_for(|active| !active.contains_key(&accepted.session_id))
                .await;
        });
    }

    /// Observe an idle session's live `Agent` and construction provenance
    /// without reading persisted storage or blocking an in-flight turn.
    pub async fn inspect_idle_gateway_session<R>(
        &self,
        id: &str,
        f: impl FnOnce(&Agent, &str, Option<zeroclaw_config::live::ConfigRevision>, u64) -> R,
    ) -> Option<R> {
        let live = self.sessions.lock().await.get(id).cloned()?;
        let session = live.session.try_lock().ok()?;
        Some(f(
            &session.agent,
            live.agent_alias.as_ref(),
            session.config_revision,
            session.alias_generation,
        ))
    }

    /// Replace the operator route fields of `result` with this server's view
    /// of `session_id`. Fields already there are always removed, so a stored
    /// result cannot carry another socket's or an earlier route's values; they
    /// come back only when the configured probe returns `Some`.
    pub async fn stamp_operator_route(&self, session_id: &str, result: &mut Value) {
        if let Some(meta) = result
            .pointer_mut("/_meta/zeroclaw")
            .and_then(Value::as_object_mut)
        {
            meta.remove("codexUsageAvailable");
            meta.remove("activeRoute");
        }
        let Some(probe) = &self.operator_route_probe else {
            return;
        };
        if let Some(route) = self
            .inspect_idle_gateway_session(session_id, |agent, _, _, _| probe(agent))
            .await
            .flatten()
        {
            result["_meta"]["zeroclaw"]["codexUsageAvailable"] = route.codex_usage_available.into();
            result["_meta"]["zeroclaw"]["activeRoute"] = route.active_route;
        }
    }

    /// Dispatch an admitted gateway turn with the same cancellation token that reconnect uses.
    pub async fn gateway_prompt(
        &self,
        id: Value,
        params: &Value,
        cancel: tokio_util::sync::CancellationToken,
        refresh: bool,
    ) {
        if refresh {
            let refreshed = async {
                self.handle_session_close(params).await?;
                self.handle_session_resume(params).await
            }
            .await;
            if let Err(e) = refreshed {
                self.write_prompt_error(id, params, e).await;
                return;
            }
        }
        match self.run_prompt(params, cancel).await {
            Ok(mut value) => {
                if let Some(session_id) = value
                    .get("sessionId")
                    .or_else(|| params.get("sessionId"))
                    .or_else(|| params.get("session_id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                {
                    self.stamp_operator_route(&session_id, &mut value).await;
                }
                self.write_result(id, value).await;
            }
            Err(e) => self.write_prompt_error(id, params, e).await,
        }
    }

    /// A failed turn can leave a switched provider installed, so its error
    /// carries the route fields too, in `error.data._meta.zeroclaw`.
    async fn write_prompt_error(&self, id: Value, params: &Value, error: RpcError) {
        let mut data = error.wire_data().unwrap_or_else(|| serde_json::json!({}));
        if let Some(session_id) = params
            .get("sessionId")
            .or_else(|| params.get("session_id"))
            .and_then(Value::as_str)
        {
            self.stamp_operator_route(session_id, &mut data).await;
        }
        let data = Some(data).filter(|data| data.as_object().is_none_or(|d| !d.is_empty()));
        self.write_error_with_data(id, error.code, &error.message, data)
            .await;
    }

    /// Route a reattached client's answer back to the original pending ACP request.
    pub fn answer_request(&self, id: &str, response: &Value) {
        self.rpc.dispatch_response(
            id,
            response.get("result").cloned(),
            response
                .get("error")
                .and_then(|e| serde_json::from_value(e.clone()).ok()),
        );
    }

    async fn run_prompt(
        &self,
        params: &Value,
        cancel_token: tokio_util::sync::CancellationToken,
    ) -> RpcResult {
        let session_id = params
            .get("sessionId")
            .or_else(|| params.get("session_id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| RpcError {
                code: INVALID_PARAMS,
                message: "Missing required parameter: sessionId".to_string(),
                data: None,
            })?
            .to_string();

        // Clone the Arc so the session stays visible in the map throughout the
        // turn. `session/stop` and the reaper can still find it; they will
        // block on the inner Mutex until the turn completes.
        let session_arc = {
            let sessions = self.sessions.lock().await;
            sessions.get(&session_id).cloned().ok_or_else(|| RpcError {
                code: SESSION_NOT_FOUND,
                message: format!("Session not found: {session_id}"),
                data: None,
            })?
        };

        // Snapshot attribution + workspace before releasing the outer lock.
        // Workspace is required to materialize `resource.blob` into uploads/.
        let (agent_alias, model_provider, model, workspace_dir) = {
            // Try-lock: if the inner lock is held by an active turn, we'll
            // reject below via register_cancel_token anyway. Use a brief
            // non-blocking peek so we can log the alias even on the error path.
            if let Ok(s) = session_arc.session.try_lock() {
                (
                    session_arc.agent_alias.to_string(),
                    s.model_provider.clone(),
                    s.model.clone(),
                    s.workspace_dir.clone(),
                )
            } else {
                (
                    session_arc.agent_alias.to_string(),
                    String::new(),
                    String::new(),
                    String::new(),
                )
            }
        };

        // Reserve the session turn BEFORE materializing attachments. Materializing
        // `resource.blob` parts writes files into uploads/; two concurrent prompts for
        // the same session must not both perform that side effect before one is
        // rejected with SESSION_BUSY. Reserve first, then do the work.
        self.register_cancel_token(&session_id, cancel_token.clone())?;

        // Hold the per-session finalization gate for the rest of the prompt,
        // including the terminal transcript persistence that runs inside the
        // spawned turn task (awaited below). `session/load`/`session/resume`
        // acquire the same gate before reading the store, so a concurrent restore
        // waits for this turn to commit instead of seeding a replacement agent
        // from pre-append rows — closing the window that persists even after
        // `session/close`/`session/stop` remove the live map entry. Acquired
        // after the `register_cancel_token` busy-check so only the single active
        // prompt holds it (a concurrent prompt is already rejected above).
        let finalize_gate = self.session_gate(&session_id);
        let _finalize_guard = finalize_gate.lock().await;

        // Revalidate the captured session generation now that we hold the gate.
        // Admission (clone + `register_cancel_token`) happens before this gate is
        // acquired, so between then and here a `session/close` or `session/stop`
        // may have removed the live map entry and a `session/load`/`session/resume`
        // may have installed a replacement agent seeded from durable history.
        // Running the captured (now superseded) `Arc<Session>` would append this
        // turn's output onto an obsolete generation after the replacement was
        // seeded. If the map entry is gone or is no longer the Arc we captured,
        // release the reservation and abort instead.
        {
            let sessions = self.sessions.lock().await;
            let still_current = sessions
                .get(&session_id)
                .is_some_and(|current| Arc::ptr_eq(current, &session_arc));
            if !still_current {
                drop(sessions);
                self.remove_cancel_token(&session_id);
                return Err(RpcError {
                    code: SESSION_NOT_FOUND,
                    message: format!(
                        "Session {session_id} was closed or replaced before the prompt could run"
                    ),
                    data: None,
                });
            }
        }

        let (turn_lifecycle_alias, turn_lifecycle_generation) = {
            let session = session_arc.session.lock().await;
            (
                session_arc.agent_alias.to_string(),
                session.alias_generation,
            )
        };
        let lifecycle_turn = match self
            .agent_lifecycle
            .reserve_turn_at(turn_lifecycle_alias, turn_lifecycle_generation)
        {
            Ok(lease) => lease,
            Err(error) => {
                self.remove_cancel_token(&session_id);
                return Err(Self::agent_admission_error(error));
            }
        };

        let prompt = match Self::materialize_prompt(
            params,
            if workspace_dir.is_empty() {
                None
            } else {
                Some(Path::new(&workspace_dir))
            },
        ) {
            Ok(prompt) => prompt,
            Err(e) => {
                // Release the reservation we just took so a bad attachment doesn't
                // wedge the session for subsequent prompts.
                self.remove_cancel_token(&session_id);
                return Err(e);
            }
        };

        let session_id_s = session_id.clone();
        let agent_alias_s = agent_alias.clone();
        let model_provider_s = model_provider.clone();
        let model_s = model.clone();
        ::zeroclaw_log::scope!(
            agent_alias: agent_alias_s.as_str(),
            model_provider: model_provider_s.as_str(),
            model: model_s.as_str(),
            session_key: session_id_s.as_str(),
            channel: "acp",
        => async move {

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Start).with_category(::zeroclaw_log::EventCategory::Channel)
                .with_attrs(::serde_json::json!({
                    "prompt_len": prompt.len(),
                })),
            "ACP session/prompt turn starting"
        );

        // Turn already reserved (and `cancel_token` created) before materialization.
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(100);

        let config = self.config_snapshot();
        let cost_tracker = self.cost_tracker.clone().or_else(|| {
            CostTracker::get_or_init_global(config.cost.clone(), &config.data_dir)
        });
        let cost_pricing = std::sync::Arc::new(
            zeroclaw_runtime::agent::cost::build_model_provider_pricing(&config),
        );

        let (steering_tx, mut steering_rx) = tokio::sync::mpsc::channel::<SteeringInput>(32);
        self.register_steering_sender(&session_id, steering_tx);

        // Move the Arc into the spawned task and lock inside it.  The inner
        // Mutex stays locked for the duration of the turn, preventing
        // concurrent stop/reap from touching the agent mid-turn. The outer
        // map entry remains in place. Terminal persistence also runs inside the
        // task, under the same lock, so `session/close`/`session/stop` (which
        // await this lock) cannot expose the session for reload before the
        // terminal transcript is committed.
        let session_id_for_task = session_id.clone();
        let persist_store = self.store.clone();
        let persist_session_id = session_id.clone();
        let user_prompt_for_consolidation = prompt.clone();
        let session_arc_for_plan = Arc::clone(&session_arc);
        let turn_handle = zeroclaw_spawn::spawn!(async move {
            let _lifecycle_turn = lifecycle_turn;
            let mut session = session_arc.session.lock().await;
            let (turn_alias, turn_provider, turn_model) = session.agent.attribution_fields();
            let history_trim_generation_before_turn = session.agent.history_trim_generation();
            // Stamp the resolved per-turn alias so `/api/cost?agent=<alias>`
            // attributes this spend.
            let cost_context = cost_tracker.map(|tracker| {
                zeroclaw_runtime::agent::cost::ToolLoopCostTrackingContext::new(
                    tracker,
                    cost_pricing,
                )
                .with_agent_alias(&turn_alias)
            });
            let span_session = session_id_for_task.clone();
            let result = {
                use ::zeroclaw_log::Instrument as _;
                let span = ::zeroclaw_log::info_span!(
                    target: "zeroclaw_log_internal_scope",
                    "zeroclaw_scope",
                    session_key = %span_session,
                    agent_alias = %turn_alias,
                    model_provider = %turn_provider,
                    model = %turn_model,
                    channel = "acp",
                );
                zeroclaw_runtime::agent::loop_::scope_session_key(
                    Some(session_id_for_task),
                    zeroclaw_runtime::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                        cost_context,
                        session
                            .agent
                            .turn_streamed_for_acp(
                                &prompt,
                                event_tx,
                                Some(cancel_token),
                                Some(&mut steering_rx),
                                false,
                            )
                            .instrument(span),
                    ),
                )
                .await
            };
            session.last_active = Instant::now();

            // Per ACP spec a cancelled turn is a terminal outcome, not an error.
            // Detect via ToolLoopCancelled propagated through anyhow.
            let was_cancelled = match &result {
                Err(e) => zeroclaw_runtime::agent::loop_::is_tool_loop_cancelled(&e.error),
                Ok(_) => false,
            };

            // A failed or cancelled turn still leaves a user-visible transcript
            // (prompt, completed tool activity, partial assistant text) on
            // `StreamedTurnError::new_messages`; persisting only successful turns
            // dropped it on the next `session/load`. Persist every terminal
            // outcome here, still holding the session lock, so a racing
            // close/stop/load observes the committed rows.
            // The match is the task's return value; its guard (`session`) drops
            // only after this — i.e. after terminal persistence has committed.
            // The agent determines which turns survived. Its history is a
            // provider projection, so it cannot supply prior client rows.
            let trimmed = session.agent.history_trim_generation() != history_trim_generation_before_turn;
            match result {
                Ok(success) => {
                    let has_messages = !success.new_messages.is_empty() || trimmed;
                    let transcript_persisted = persist_store.is_some() && has_messages &&
                        Self::persist_terminal_turn(
                            &mut session, persist_store, persist_session_id, success.new_messages, trimmed,
                        ).await.is_ok();
                    let (_, live_provider_ref, live_model) = session.agent.attribution_fields();
                    let fallback_limits = success.final_context_limits.is_none().then(|| {
                        session
                            .agent
                            .context_limits_for_route(&success.provider_name, &success.model)
                    });
                    let consolidation_target = session.consolidation_memory.as_ref().map(|memory| {
                        (Arc::clone(memory), live_provider_ref.clone(), live_model)
                    });
                    TerminalOutcome::Success {
                        response: success.response,
                        transcript_persisted,
                        provider_name: success.provider_name,
                        model: success.model,
                        live_provider_ref,
                        final_context_limits: success.final_context_limits,
                        fallback_limits,
                        safeguard_fallback: success.safeguard_fallback,
                        consolidation_target,
                    }
                }
                Err(failure) if was_cancelled => {
                    // The failed/cancelled durability contract is the whole point
                    // of this change, so retain a persistence failure and surface
                    // it to the caller instead of reporting a clean cancellation.
                    let persist_error = Self::persist_terminal_turn(
                        &mut session,
                        persist_store,
                        persist_session_id,
                        Self::cancelled_turn_transcript(failure.new_messages),
                        trimmed,
                    ).await.err();
                    TerminalOutcome::Cancelled { persist_error }
                }
                Err(failure) => {
                    let (error, rpc_error) = acp_turn_failure(&failure.error);
                    // A rejected prompt (e.g. empty/whitespace) fails before
                    // producing any transcript, leaving `new_messages` empty.
                    // Keep the old no-write behavior there so repeating an
                    // invalid request doesn't accrete assistant-only failure
                    // markers into `session/load`. Only persist — with the
                    // marker — when the turn produced visible work.
                    let persist_error = if failure.new_messages.is_empty() {
                        None
                    } else {
                        // Snapshot and delta still contain the original media.
                        // Only the live provider copy should omit rejected media.
                        let degraded = session.agent.degrade_trailing_turn_media();
                        if degraded > 0 {
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Write).with_category(::zeroclaw_log::EventCategory::Channel)
                                    .with_outcome(::zeroclaw_log::EventOutcome::Success)
                                    .with_attrs(::serde_json::json!({
                                        "session_id": persist_session_id,
                                        "degraded_media_refs": degraded,
                                    })),
                                "Degraded rejected attachments in live ACP history after a failed turn"
                            );
                        }
                        Self::persist_terminal_turn(
                            &mut session,
                            persist_store,
                            persist_session_id,
                            Self::failed_turn_transcript(failure.new_messages),
                            trimmed,
                        ).await.err()
                    };
                    TerminalOutcome::Failed {
                        error,
                        rpc_error,
                        persist_error,
                    }
                }
            }
        });

        let mut accumulated_text = String::new();
        let mut tool_call_count: u32 = 0;
        let mut usage_fold = UsageFold::default();
        let mut context_display = ContextDisplay::default();
        // Titles announced on `tool_call` must be restated on `tool_call_update`.
        // ACP clients replace the displayed title with the update's title, and
        // the result event does not carry the original arguments.
        let mut tool_titles: HashMap<String, String> = HashMap::new();
        // Latest whole-list plan emitted this turn (TodoWrite). Persisted
        // durably after the turn so external ACP clients get the same
        // resume/restart replay the daemon RPC bridge already provides.
        let mut latest_plan: Option<Vec<PlanEntry>> = None;
        while let Some(event) = event_rx.recv().await {
            context_display.observe(&event);
            if let TurnEvent::Usage {
                input_tokens,
                accepted,
                ..
            } = &event
            {
                usage_fold.apply_ref(&event);
                if let Some(store) = &self.store {
                    let (tokens, is_accepted) = (*input_tokens, *accepted);
                    persist_acp_usage_snapshot_ordered(store, &session_id, tokens, is_accepted)
                        .await;
                }
                continue;
            }
            // Emit attributable span logs for every tool call and result.
            // Attribution (agent_alias, model_provider, session_key) flows
            // from the enclosing spans — not repeated here in attrs.
            match &event {
                TurnEvent::ToolCall { id, name, args } => {
                    tool_call_count += 1;
                    tool_titles.insert(id.clone(), acp_tool_title(name, args));
                    ::zeroclaw_log::record!(
                        DEBUG,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Start).with_category(::zeroclaw_log::EventCategory::Channel)
                            .with_attrs(::serde_json::json!({
                                "tool_call_id": id,
                                "tool": name,
                                "args_len": args.to_string().len(),
                            })),
                        "ACP tool call dispatched"
                    );
                }
                TurnEvent::ToolResult {
                    id, name, output, ..
                } => {
                    ::zeroclaw_log::record!(
                        DEBUG,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Complete).with_category(::zeroclaw_log::EventCategory::Channel)
                            .with_outcome(::zeroclaw_log::EventOutcome::Success)
                            .with_attrs(::serde_json::json!({
                                "tool_call_id": id,
                                "tool": name,
                                "output_len": output.len(),
                            })),
                        "ACP tool call completed"
                    );
                }
                TurnEvent::Chunk { delta } => {
                    accumulated_text.push_str(delta);
                }
                TurnEvent::Plan { entries } => {
                    // Whole-list replace: keep only the latest plan for
                    // post-turn durable persistence.
                    latest_plan = Some(entries.clone());
                }
                _ => {}
            }
            let remembered_title = match &event {
                TurnEvent::ToolResult { id, .. } => tool_titles.get(id).cloned(),
                _ => None,
            };
            if let Some(notification) = notification_for_turn_event_titled(
                &session_id,
                &event,
                remembered_title.as_deref(),
            ) {
                self.write_notification(&notification).await;
            }
        }

        // Remove the cancel token and steering sender regardless of outcome —
        // the turn is over. Lock poisoned invariant: same as the insert sites.
        self.remove_cancel_token(&session_id);
        self.remove_steering_sender(&session_id);

        let outcome = turn_handle.await.map_err(|e| RpcError {
            code: INTERNAL_ERROR,
            message: format!("Agent task panicked: {e}"),
            data: None,
        })?;

        // The terminal transcript was already persisted inside the turn task,
        // under the session lock. Here we only render the client-facing result,
        // notifications, and logs for each outcome.
        let (
            result_text,
            transcript_persisted,
            active_provider,
            active_model,
            live_provider_ref,
            final_context_limits,
            fallback_limits,
            safeguard_fallback,
            consolidation_target,
        ) = match outcome {
            TerminalOutcome::Success {
                response,
                transcript_persisted,
                provider_name,
                model,
                live_provider_ref,
                final_context_limits,
                fallback_limits,
                safeguard_fallback,
                consolidation_target,
            } => (
                response,
                transcript_persisted,
                provider_name,
                model,
                live_provider_ref,
                final_context_limits,
                fallback_limits,
                safeguard_fallback,
                consolidation_target,
            ),
            TerminalOutcome::Cancelled { persist_error } => {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Complete).with_category(::zeroclaw_log::EventCategory::Channel)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "tool_calls": tool_call_count,
                            "stop_reason": "cancelled",
                        })),
                    "ACP session/prompt turn cancelled"
                );
                self.write_notification(&Self::turn_cancelled_notification(&session_id))
                    .await;
                // The turn was cancelled live, but if its transcript could not be
                // committed the durability contract was not met — surface that
                // rather than reporting a clean cancellation.
                if let Some(detail) = persist_error {
                    return Err(RpcError {
                        code: INTERNAL_ERROR,
                        message: format!(
                            "Turn cancelled, but its transcript could not be persisted and may be lost on reload: {detail}"
                        ),
                        data: None,
                    });
                }
                let mut result = Self::cancelled_prompt_result(session_id, &accumulated_text);
                result["_meta"]["zeroclaw"]["transcriptPersisted"] = self.store.is_some().into();
                return Ok(result);
            }
            TerminalOutcome::Failed {
                error,
                mut rpc_error,
                persist_error,
            } => {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail).with_category(::zeroclaw_log::EventCategory::Channel)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "error": error,
                        })),
                    "ACP session/prompt turn failed"
                );
                if let Some(detail) = persist_error {
                    // The turn already failed; say so, and say that its
                    // transcript did not survive either, without losing the
                    // localized message the client renders.
                    rpc_error.message = format!(
                        "{} (its transcript also could not be persisted: {detail})",
                        rpc_error.message
                    );
                }
                return Err(rpc_error);
            }
        };

        // Fire-and-forget post-turn memory consolidation for sessions with a
        // real memory store and `auto_save` enabled (e.g. WebChat sessions).
        if let Some((mem, consolidation_provider_ref, consolidation_model)) = consolidation_target {
            let consolidation_config = self.config_snapshot();
            let memory_config = consolidation_config.memory.clone();
            let assistant_resp = result_text.clone();
            let record_session_id = session_id.clone();
            zeroclaw_spawn::spawn!(async move {
                let Some((model_provider, model, temperature)) = build_consolidation_model(
                    &consolidation_config,
                    &consolidation_provider_ref,
                    &consolidation_model,
                ) else {
                    ::zeroclaw_log::record!(
                        INFO,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Skip)
                            .with_category(::zeroclaw_log::EventCategory::Channel)
                            .with_attrs(::serde_json::json!({
                                "session_id": record_session_id,
                                "reason": "no consolidation model",
                            })),
                        "ACP memory consolidation skipped"
                    );
                    return;
                };
                let mut report = zeroclaw_memory::consolidation::ConsolidationReport::default();
                let result = zeroclaw_memory::consolidation::consolidate_turn_reporting(
                    model_provider.as_ref(),
                    &model,
                    temperature,
                    mem.as_ref(),
                    &memory_config,
                    &user_prompt_for_consolidation,
                    &assistant_resp,
                    &mut report,
                )
                .await;
                // Keys only, never memory content: the record that links
                // each stored row to its session.
                let mut attrs = ::serde_json::json!({
                    "session_id": record_session_id,
                    "daily_key": report.daily_key,
                    "core_keys": report.core_keys,
                    "merged_keys": report.merged_keys,
                    "duplicates_skipped": report.duplicates_skipped,
                });
                let outcome = match result {
                    Ok(()) => ::zeroclaw_log::EventOutcome::Success,
                    Err(e) => {
                        attrs["error"] = ::serde_json::Value::String(format!("{e}"));
                        ::zeroclaw_log::EventOutcome::Failure
                    }
                };
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Write)
                        .with_category(::zeroclaw_log::EventCategory::Channel)
                        .with_outcome(outcome)
                        .with_attrs(attrs),
                    "ACP memory consolidation recorded"
                );
            });
        }

        // Durably persist the latest TodoWrite plan for this turn so it
        // replays on session/resume (best-effort; the live emission above
        // already reached the client). Whole-list replace, including an
        // empty list (a cleared plan).
        if let Some(entries) = latest_plan {
            self.persist_turn_plan(&session_id, &session_arc_for_plan, entries)
                .await;
        }

        // Surface an at-most-one safety-safeguard downgrade notice just before
        // returning the terminal `session/prompt` result. Display-only and
        // privacy-preserving: `SafeguardFallbackDisplay` omits `category`.
        if let Some(notification) =
            Self::safeguard_fallback_notification(&session_id, safeguard_fallback.as_ref())
        {
            self.write_notification(&notification).await;
        }

        let total_tokens = usage_fold.total_tokens();
        let usage_by_provider_vec = usage_fold.take_sorted_entries();
        let cost_usd = UsageFold::total_cost_usd(&usage_by_provider_vec);
        let (max_context_tokens, model_context_window) = done_frame_context_limits(
            final_context_limits,
            usage_fold.last_context_token_budget,
            usage_fold.last_model_context_window,
            fallback_limits,
        );
        let effective_model = usage_fold.last_model.as_deref().unwrap_or(&active_model);
        let provider_ref_full = usage_fold
            .last_provider_ref
            .as_deref()
            .unwrap_or(&active_provider);

        let mut zeroclaw_meta = serde_json::json!({
            "transcriptPersisted": transcript_persisted,
            "inputTokens": usage_fold.total_input_tokens,
            "outputTokens": usage_fold.total_output_tokens,
            "tokensUsed": total_tokens,
            "costUsd": cost_usd,
            "model": effective_model,
            "provider": live_provider_ref,
            "providerRef": provider_ref_full,
            "maxContextTokens": max_context_tokens,
            "lastInputTokens": usage_fold.last_input_tokens,
            "lastServingProviderRef": usage_fold.last_provider_ref,
            "lastServingModel": usage_fold.last_model,
            "usageByProvider": usage_by_provider_vec.iter().map(|e| serde_json::json!({
                "providerRef": e.provider_ref,
                "model": e.model,
                "inputTokens": e.input_tokens,
                "outputTokens": e.output_tokens,
                "cachedInputTokens": e.cached_input_tokens,
                "costUsd": e.cost_usd,
            })).collect::<Vec<_>>(),
        });
        if let Some(window) = model_context_window {
            zeroclaw_meta["modelContextWindow"] = serde_json::Value::from(window);
        }
        if let Some((input, source)) = context_display.trimmed_input() {
            zeroclaw_meta["contextInputTokens"] = input.into();
            if let Some(source) = source {
                zeroclaw_meta["contextInputTokensSource"] = source.into();
            }
        }

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Complete).with_category(::zeroclaw_log::EventCategory::Channel)
                .with_outcome(::zeroclaw_log::EventOutcome::Success)
                .with_attrs(::serde_json::json!({
                    "tool_calls": tool_call_count,
                    "response_len": result_text.len(),
                    "stop_reason": "end_turn",
                    "input_tokens": usage_fold.total_input_tokens,
                    "output_tokens": usage_fold.total_output_tokens,
                    "tokens_used": total_tokens,
                    "cost_usd": cost_usd,
                    "last_input_tokens": usage_fold.last_input_tokens,
                })),
            "ACP session/prompt turn complete"
        );

        Ok(Self::prompt_result_with_meta(
            session_id,
            "end_turn",
            result_text,
            zeroclaw_meta,
        ))

        }).await
    }

    fn register_cancel_token(
        &self,
        session_id: &str,
        cancel_token: tokio_util::sync::CancellationToken,
    ) -> std::result::Result<(), RpcError> {
        let mut tokens = self
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops");
        if tokens.contains_key(session_id) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_category(::zeroclaw_log::EventCategory::Channel)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"session_id": session_id})),
                "ACP session/prompt rejected: session already has an active turn"
            );
            return Err(RpcError {
                code: SESSION_BUSY,
                message: format!("Session already has an active prompt turn: {session_id}"),
                data: None,
            });
        }
        tokens.insert(session_id.to_string(), cancel_token);
        Ok(())
    }

    fn remove_cancel_token(&self, session_id: &str) {
        self.cancel_tokens
            .lock()
            .expect("cancel_tokens lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops")
            .remove(session_id);
    }

    fn register_steering_sender(&self, session_id: &str, tx: mpsc::Sender<SteeringInput>) {
        self.steering_senders
            .lock()
            .expect("steering_senders lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops")
            .insert(session_id.to_string(), tx);
    }

    fn remove_steering_sender(&self, session_id: &str) {
        self.steering_senders
            .lock()
            .expect("steering_senders lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops")
            .remove(session_id);
    }

    /// The per-session finalization gate (see [`Self::session_gates`]). A
    /// `session/prompt` turn holds it for its whole duration, including terminal
    /// persistence; `session/load`/`session/resume` acquire it before reading the
    /// store so a restore waits for an in-flight prompt to commit rather than
    /// seeding a replacement agent from pre-append rows.
    /// Take the session's finalization gate, arranging for the map entry to be
    /// reclaimed if the caller leaves without registering a session.
    ///
    /// `session_gate` creates the entry on a miss, and a restore has to take it
    /// *before* the session-limit, already-active, and store-existence checks so
    /// it cannot read the store underneath an in-flight prompt. Those checks
    /// reject client-supplied session ids, so without this every rejected id
    /// would leave a permanent `session_gates` entry that a client can grow
    /// without bound. Call `disarm` once the session is registered; from then on
    /// `session/close` owns reclamation.
    fn restore_gate(&self, session_id: &str) -> RestoreGate<'_> {
        RestoreGate {
            server: self,
            session_id: session_id.to_string(),
            armed: true,
        }
    }

    fn session_gate(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.session_gates
            .lock()
            .expect("session_gates lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops")
            .entry(session_id.to_string())
            .or_default()
            .clone()
    }

    /// Drop idle live sessions whose inactivity timeout has elapsed, then
    /// reclaim each reaped session's finalization gate. Close and stop already
    /// drop their gate references before reclaiming; the idle path must do the
    /// same or `session_gates` grows with every expired session that is never
    /// explicitly closed.
    ///
    /// Reaping holds the sessions lock only while removing expired entries.
    /// Gate reclamation runs afterwards so a concurrent restore can take the
    /// same gate: `reclaim_session_gate` leaves a still-referenced entry in
    /// place, and a later close/stop/reap retries once the last borrower
    /// leaves.
    async fn reap_expired_sessions(&self) {
        let timeout = Duration::from_secs(self.acp_config.session_timeout_secs);
        let reaped_ids = {
            let mut sessions = self.sessions.lock().await;
            let before = sessions.len();
            let mut reaped_ids = Vec::new();
            sessions.retain(|id, live| {
                // Never reap a session whose inner lock is held — it has an
                // active prompt turn in flight and is by definition not idle.
                match live.session.try_lock() {
                    Ok(session) => {
                        let expired = session.last_active.elapsed() > timeout;
                        if expired {
                            ::zeroclaw_log::record!(
                                DEBUG,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                )
                                .with_category(::zeroclaw_log::EventCategory::Channel)
                                .with_attrs(::serde_json::json!({
                                    "id": id,
                                    "agent_alias": live.agent_alias.as_ref(),
                                    "model_provider": session.model_provider,
                                    "model": session.model,
                                })),
                                "Session expired after inactivity"
                            );
                            reaped_ids.push(id.clone());
                        }
                        !expired
                    }
                    Err(_) => true,
                }
            });
            let reaped = before - sessions.len();
            if reaped > 0 {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_category(::zeroclaw_log::EventCategory::Channel)
                        .with_attrs(::serde_json::json!({"reaped": reaped})),
                    "Reaped expired session(s)"
                );
            }
            reaped_ids
        };
        for session_id in reaped_ids {
            // Hold the finalization gate across claim release, matching
            // close/stop. Reap removes the live entry first, so a restore
            // can otherwise reuse this connection's claim and then lose it
            // when the reaper finally drops the lease.
            let finalize_gate = self.session_gate(&session_id);
            let finalize_guard = finalize_gate.lock().await;
            let restored = {
                let sessions = self.sessions.lock().await;
                let loading = self.loading_sessions.lock().await;
                sessions.contains_key(&session_id) || loading.contains(&session_id)
            };
            if !restored {
                self.release_session_claim(&session_id);
            }
            drop(finalize_guard);
            drop(finalize_gate);
            self.reclaim_session_gate(&session_id);
        }
    }

    async fn bind_adopted_session_channel(
        self: &Arc<Self>,
        session_id: &str,
        live: Arc<LiveSession>,
    ) {
        if let Ok(mut session) = live.session.try_lock() {
            self.register_session_channel(session_id, &live, &mut session.agent)
                .await;
            return;
        }
        let server = Arc::clone(self);
        let session_id = session_id.to_string();
        zeroclaw_spawn::spawn!(async move {
            let mut session = live.session.lock().await;
            server
                .register_session_channel(&session_id, &live, &mut session.agent)
                .await;
        });
    }

    async fn register_session_channel(
        &self,
        session_id: &str,
        live: &Arc<LiveSession>,
        agent: &mut Agent,
    ) {
        // A previous holder can retain its map entry until the prompt drains.
        // Handoff takes this same map lock before transferring the claim.
        let sessions = self.sessions.lock().await;
        if sessions
            .get(session_id)
            .is_none_or(|entry| !Arc::ptr_eq(entry, live))
            || self.session_owner(session_id) != Some(self.owner_id)
        {
            return;
        }
        let acp_channel = Arc::new(AcpChannel::new(
            "acp",
            session_id.to_string(),
            Arc::clone(&self.rpc),
            Duration::from_secs(self.acp_config.session_timeout_secs),
            self.client_elicitation_capabilities(),
        ));
        agent.set_channel_name("acp".to_string());
        agent.channel_handles().register_channel("acp", acp_channel);
    }

    fn unregister_session_channel_if_owned(&self, session_id: &str, agent: &Agent) {
        // Close and stop have removed the entry under the same map lock that
        // adoption uses to transfer the claim. No new handoff can start from
        // this connection, but an earlier one may have rebound the shared agent.
        if self.session_owner(session_id) == Some(self.owner_id) {
            agent.channel_handles().unregister_channel("acp");
        }
    }

    /// Release each session as its own requests drain. A pending load or new
    /// request can still publish a session, so take a fresh snapshot on wake.
    async fn release_connection(&self) {
        use futures_util::stream::{FuturesUnordered, StreamExt};

        let mut requests = self.inflight_requests.subscribe();
        let mut releasing = HashSet::new();
        let mut cleanups = FuturesUnordered::new();
        loop {
            let drained = {
                let sessions = self.sessions.lock().await;
                let active = requests.borrow_and_update();
                for id in sessions.keys() {
                    if !active.contains_key(id) && releasing.insert(id.clone()) {
                        cleanups.push(self.release_disconnected_session(id.clone()));
                    }
                }
                active.is_empty()
            };
            // An adopted session's gate may already belong to its new prompt.
            // Keep scheduling other sessions while that cleanup is parked.
            tokio::select! {
                _ = requests.changed(), if !drained => {}
                Some(id) = cleanups.next(), if !cleanups.is_empty() => {
                    releasing.remove(&id);
                }
                else => break,
            }
        }
        for session_id in self.release_owner_claims() {
            self.reclaim_session_gate(&session_id);
        }
    }

    async fn release_disconnected_session(&self, session_id: String) -> String {
        let finalize_gate = self.session_gate(&session_id);
        let finalize_guard = finalize_gate.lock().await;
        // Adoption transfers the claim before releasing this map lock.
        // Once removed, the entry cannot be adopted from this connection.
        let (session_arc, adopted) = {
            let mut sessions = self.sessions.lock().await;
            let live = sessions.remove(&session_id);
            (live, self.session_owned_by_other(&session_id))
        };
        if let Some(session_arc) = session_arc
            && !adopted
        {
            let session = session_arc.session.lock().await;
            session.agent.channel_handles().unregister_channel("acp");
            drop(session);
        }
        self.remove_cancel_token(&session_id);
        self.remove_steering_sender(&session_id);
        // Same claim-release ordering as `session/close`: keep the gate
        // until the lease is gone so a restore cannot reuse it.
        if !adopted {
            self.release_session_claim(&session_id);
        }
        drop(finalize_guard);
        drop(finalize_gate);
        self.reclaim_session_gate(&session_id);
        session_id
    }

    async fn release_loading_reservation(&self, session_id: &str) {
        self.loading_sessions.lock().await.remove(session_id);
        self.release_session_claim(session_id);
    }

    // The dashboard shares operator session ids across tabs. Only stop retries
    // for a published session on another connected operator socket. A claim
    // alone can still be a transient reservation during setup or handoff.
    async fn operator_session_conflict_data(&self, session_id: &str) -> Option<Value> {
        if self.principal_id.is_some() || self.scoped_grants.is_some() {
            return None;
        }
        let holder = self.live_holder(session_id)?;
        if holder.owner_id == self.owner_id
            || holder.principal_id.is_some()
            || holder.scoped_grants.is_some()
        {
            return None;
        }
        // Callers release their own maps first. Wait only for membership,
        // never the prompt's session lock or finalization gate.
        let sessions = holder.sessions.lock().await;
        (sessions.contains_key(session_id)
            && holder.connection_live.load(Ordering::SeqCst)
            && self.session_owner(session_id) == Some(holder.owner_id))
        .then(|| serde_json::json!({"code": "SESSION_ALREADY_ACTIVE"}))
    }

    fn session_owned_by_other(&self, session_id: &str) -> bool {
        self.session_owner(session_id)
            .is_some_and(|owner| owner != self.owner_id)
    }

    fn session_owner(&self, session_id: &str) -> Option<u64> {
        let owners = self.lifecycle.live_owners.lock().expect(
            "live_owners lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops",
        );
        owners.get(session_id).copied()
    }

    fn claim_session(&self, session_id: &str) -> bool {
        let mut owners = self.lifecycle.live_owners.lock().expect(
            "live_owners lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops",
        );
        match owners.get(session_id) {
            Some(owner) if *owner != self.owner_id => false,
            Some(_) => true,
            None => {
                owners.insert(session_id.to_string(), self.owner_id);
                drop(owners);
                self.remember_live_holder(session_id);
                true
            }
        }
    }

    fn transfer_session_claim(&self, session_id: &str, from_owner: u64) -> bool {
        let mut owners = self.lifecycle.live_owners.lock().expect(
            "live_owners lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops",
        );
        match owners.get(session_id) {
            Some(owner) if *owner == from_owner => {
                owners.insert(session_id.to_string(), self.owner_id);
                drop(owners);
                self.remember_live_holder(session_id);
                true
            }
            Some(owner) if *owner == self.owner_id => {
                drop(owners);
                self.remember_live_holder(session_id);
                true
            }
            None => {
                owners.insert(session_id.to_string(), self.owner_id);
                drop(owners);
                self.remember_live_holder(session_id);
                true
            }
            Some(_) => false,
        }
    }

    fn release_session_claim(&self, session_id: &str) {
        let mut owners = self.lifecycle.live_owners.lock().expect(
            "live_owners lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops",
        );
        if owners.get(session_id) == Some(&self.owner_id) {
            owners.remove(session_id);
            drop(owners);
            self.forget_live_holder(session_id);
        }
    }

    fn release_owner_claims(&self) -> Vec<String> {
        let mut owners = self.lifecycle.live_owners.lock().expect(
            "live_owners lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops",
        );
        let ids: Vec<String> = owners
            .iter()
            .filter(|(_, owner)| **owner == self.owner_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            owners.remove(id);
        }
        drop(owners);
        for id in &ids {
            self.forget_live_holder(id);
        }
        ids
    }

    /// Reclaim a session's finalization gate so `session_gates` does not grow for
    /// the process lifetime as sessions are closed, stopped, or idle-reaped.
    /// The entry is dropped only when the map is its sole owner
    /// (`strong_count == 1`): if a prompt or restore still holds (or is parked
    /// on) the gate, it is left in place and reclaimed by a later
    /// `session/close`/`session/stop`/idle reap. Because a concurrent
    /// `session_gate()` create-on-miss serialises on the same `session_gates`
    /// lock, a still-referenced gate is never split into two independent locks.
    fn reclaim_session_gate(&self, session_id: &str) {
        let mut gates = self
            .session_gates
            .lock()
            .expect("session_gates lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops");
        if let Some(gate) = gates.get(session_id)
            && Arc::strong_count(gate) == 1
        {
            gates.remove(session_id);
        }
    }

    fn retained_replay_start(
        seed_pairs: &[SeededMessage],
        trim_breadcrumb: bool,
        restore_trim_event: Option<&TurnEvent>,
        stored_len: usize,
    ) -> usize {
        let dropped_messages = match restore_trim_event {
            Some(TurnEvent::HistoryTrimmed {
                dropped_messages, ..
            }) => *dropped_messages,
            _ => 0,
        };
        // Whole-turn trimming drops a prefix of the provider seed. Map that
        // boundary back to the original stored index so client replay starts
        // at the same retained turn even though repair may have removed seed
        // rows the stored transcript still contains.
        //
        // `dropped_messages` counts only real messages: a leading persisted
        // synthetic breadcrumb is excluded by the crumb-aware trim but is
        // still present in `seed_pairs`, so the seed-vector offset is the
        // dropped count plus the leading crumb row.
        // The slot can hold a summary or client context as well as the
        // omission notice. Its provenance is the stored flag, never its text.
        let seed_crumbs = usize::from(trim_breadcrumb);
        seed_pairs
            .get(dropped_messages + seed_crumbs)
            .map(|(_, original_index)| *original_index)
            .unwrap_or(stored_len)
    }

    /// Only the new breadcrumb comes from the provider seed. Persist the
    /// retained client rows with their original media and typed boundaries.
    fn trimmed_transcript(
        history: &[ConversationMessage],
        retained: &[ConversationMessage],
    ) -> Vec<ConversationMessage> {
        history.iter().find(|message| !matches!(message, ConversationMessage::Chat(chat) if chat.role == "system"))
            .into_iter().chain(retained).cloned().collect()
    }

    fn failed_turn_transcript(mut messages: Vec<ConversationMessage>) -> Vec<ConversationMessage> {
        messages.push(AcpTurnBoundary::Failed.message());
        messages
    }

    fn is_failure_boundary(message: &ConversationMessage) -> bool {
        AcpTurnBoundary::from_message(message) == Some(AcpTurnBoundary::Failed)
    }

    /// Project durable failed-turn boundaries to their localized marker for the
    /// provider seed. Runs after `degrade_failed_turn_media`, which still needs
    /// the sentinel to find the failed-turn spans; by the time the seed reaches
    /// `seed_conversation_history_with_event` the model sees the human-readable
    /// localized `[turn failed]` marker, exactly as it did when the boundary was
    /// persisted inline. The stored transcript keeps the sentinel; client
    /// replay projects it separately (`history_notifications_for_message`).
    fn project_failure_boundaries(seed: &mut [SeededMessage]) {
        let localized = zeroclaw_runtime::i18n::get_required_cli_string("turn-failed");
        for (message, _) in seed {
            if Self::is_failure_boundary(message) {
                *message = ConversationMessage::Chat(ChatMessage::assistant(localized.clone()));
            }
        }
    }

    /// ACP receives the model partial without the runtime's generic marker.
    /// The cancellation notice is replay-only and carries no actor attribution.
    fn cancelled_turn_transcript(
        mut messages: Vec<ConversationMessage>,
    ) -> Vec<ConversationMessage> {
        messages.push(AcpTurnBoundary::Cancelled.message());
        messages
    }

    fn is_cancellation_event(message: &ConversationMessage) -> bool {
        AcpTurnBoundary::from_message(message) == Some(AcpTurnBoundary::Cancelled)
    }

    /// Prepare a restored transcript (loaded from the store) for provider
    /// seeding. Shared by `session/load` and `session/resume` so both live
    /// restore paths get the same typed sanitization: drop system messages,
    /// repair an interrupted native-tool exchange while the transcript is still
    /// typed (see [`Self::repair_incomplete_tool_calls`]), and exclude the
    /// replay-only cancellation sentinel so an unverified client-cancel never
    /// re-enters the model's context. Returns the repaired transcript (which
    /// `session/load` also replays to the client), the sentinel-free seed
    /// messages for `seed_conversation_history_with_event`, and the count of
    /// repaired assistant tool-call messages for logging.
    fn sanitize_restored_history(
        messages: Vec<ConversationMessage>,
    ) -> (Vec<ConversationMessage>, Vec<SeededMessage>, usize) {
        let stored: Vec<ConversationMessage> = messages
            .into_iter()
            .filter(|message| {
                !matches!(message, ConversationMessage::Chat(chat) if chat.role == "system")
            })
            .collect();
        // The two projections diverge on purpose. `stored` is what the client
        // replays, so a tool call the turn never answered and an attachment the
        // provider rejected both stay visible: that activity happened, and the
        // durable transcript is expected to survive reload. `seed` is what the
        // next provider request is built from, so it is the only one repaired.
        // Every seed row carries the stored index it came from, so the
        // retained provider boundary maps back onto client replay after
        // repair and trimming have reshaped the seed.
        let mut seed: Vec<SeededMessage> = stored
            .iter()
            .enumerate()
            .filter(|(_, message)| !Self::is_cancellation_event(message))
            .map(|(original_index, message)| (message.clone(), original_index))
            .collect();
        let repaired = Self::repair_incomplete_tool_calls(&mut seed);
        Self::degrade_failed_turn_media(&mut seed);
        // Runs after the degradation because the failure sentinel is what
        // delimits the failed-turn spans the degradation repairs.
        Self::project_failure_boundaries(&mut seed);
        (stored, seed, repaired)
    }

    /// Drop attachment references from the messages of a turn that ended in failure.
    ///
    /// Persisting a failed turn makes its prompt durable, including media the
    /// provider rejected. Vision routing and Qwen video preparation can replay
    /// historical media, so without this the attachment that failed the turn
    /// is attached to every later request on the session: one rejection becomes a
    /// permanently poisoned transcript. The reference is replaced with a note
    /// rather than deleted so the model still sees that something was attached.
    ///
    /// A failed turn is the run of messages ending at the durable failure
    /// sentinel and beginning at the turn-opening user prompt that started it.
    /// The opening prompt is found with the shared turn-opening predicate, so
    /// a prompt-mode `[Tool results]` carrier between the prompt and the
    /// failure does not cut the span short and leave the prompt's attachment
    /// in the seed. Recognition is structural (`is_failure_boundary`), so a
    /// transcript persisted under one locale degrades correctly after a
    /// restart under another. Only the provider seed is touched; the stored
    /// transcript still retains the original attachment for the client. Each sentinel is then
    /// projected to its localized marker by `project_failure_boundaries` before
    /// the seed reaches the agent.
    fn degrade_failed_turn_media(seed: &mut [SeededMessage]) {
        let is_turn_opening = zeroclaw_runtime::agent::is_turn_opening_user_message;

        let failure_marks: Vec<usize> = seed
            .iter()
            .enumerate()
            .filter(|(_, (message, _))| Self::is_failure_boundary(message))
            .map(|(index, _)| index)
            .collect();

        for end in failure_marks {
            let start = seed[..end]
                .iter()
                .rposition(|(message, _)| is_turn_opening(message))
                .unwrap_or_default();
            for (message, _) in &mut seed[start..end] {
                zeroclaw_runtime::agent::degrade_media_in_message(message);
            }
        }
    }

    /// Repair an interrupted native-tool exchange in a restored ACP transcript
    /// while it is still typed `ConversationMessage` data. A turn that failed or
    /// was cancelled after the model emitted a tool call but before its result
    /// existed leaves an `AssistantToolCalls` whose call id no `ToolResults`
    /// ever answered; seeding it into provider history (and replaying it to the
    /// client) would carry an unmatched tool call into the next request.
    ///
    /// The repair runs here, on typed data, precisely because the shared flat
    /// preflight cannot: a genuine native call is the `AssistantToolCalls`
    /// variant, so an ordinary assistant `Chat` message whose text merely
    /// contains a `tool_calls` array is never mistaken for one. Only unpaired
    /// calls are dropped, preserving any accompanying assistant text as a plain
    /// assistant message. Orphaned `ToolResults` (a result whose call was
    /// dropped) are intentionally left to the provider adapters and
    /// `remove_orphaned_tool_messages`, which keep their id-recovery contracts.
    fn repair_incomplete_tool_calls(messages: &mut Vec<SeededMessage>) -> usize {
        let resolved: std::collections::HashSet<String> = messages
            .iter()
            .filter_map(|(message, _)| match message {
                ConversationMessage::ToolResults(results) => Some(results),
                _ => None,
            })
            .flat_map(|results| results.iter().map(|result| result.tool_call_id.clone()))
            .collect();

        let mut repaired = 0usize;
        let mut i = 0;
        while i < messages.len() {
            let ConversationMessage::AssistantToolCalls {
                text, tool_calls, ..
            } = &mut messages[i].0
            else {
                i += 1;
                continue;
            };
            let before = tool_calls.len();
            tool_calls.retain(|call| resolved.contains(&call.id));
            if tool_calls.len() == before {
                i += 1;
                continue;
            }
            repaired += 1;
            if !tool_calls.is_empty() {
                i += 1;
                continue;
            }
            // Every call was unpaired. Keep any salvageable assistant text as a
            // plain message; otherwise drop the now-empty tool-call turn.
            let salvaged = text
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(ToString::to_string);
            match salvaged {
                Some(text) => {
                    messages[i].0 = ConversationMessage::Chat(ChatMessage::assistant(text));
                    i += 1;
                }
                None => {
                    messages.remove(i);
                }
            }
        }
        repaired
    }

    /// A failed write leaves its client-only rows on this session. Never
    /// infer which turn failed from prompt equality: retries may be identical.
    async fn persist_terminal_turn(
        session: &mut Session,
        store: Option<Arc<AcpSessionStore>>,
        session_id: String,
        delta: Vec<ConversationMessage>,
        trimmed: bool,
    ) -> Result<(), String> {
        let Some(store) = store else { return Ok(()) };
        let pending = &mut session.pending_transcript;
        pending.replace |= trimmed;
        let rows = Arc::make_mut(&mut pending.rows);
        rows.extend(delta);
        let window = pending.replace.then(|| {
            let mut live = session.agent.history().iter().filter(|message| {
                !matches!(message, ConversationMessage::Chat(chat) if chat.role == "system")
            });
            let crumb = if session.agent.history_has_trim_breadcrumb() {
                live.next().cloned()
            } else {
                None
            };
            let live_messages: Vec<_> = live.cloned().collect();
            // Drop pending turns the live agent no longer holds, including a
            // middle turn removed after a failed write.
            *rows = Self::retain_live_pending_turns(rows, &live_messages);
            (crumb, live_messages)
        });
        let delta = Arc::clone(&pending.rows);
        let persisted = tokio::task::spawn_blocking(move || {
            let Some((crumb, live_messages)) = window else {
                return store.append_turn(&session_id, &delta);
            };
            let breadcrumb = crumb.is_some();
            let project = |stored: Vec<ConversationMessage>| {
                Self::project_retained_transcript(crumb.clone(), stored, &live_messages, &delta)
            };
            if live_messages.is_empty() {
                store.replace_messages_and_breadcrumb(
                    &session_id,
                    &project(Vec::new())?,
                    breadcrumb,
                )
            } else {
                store.replace_trimmed_transcript(&session_id, breadcrumb, project)
            }
        })
        .await;
        let result = Self::persist_result(persisted);
        if result.is_ok() {
            *pending = PendingTranscript::default();
        } else {
            pending.rows = Arc::new(AcpSessionStore::bounded_transcript_messages(&pending.rows));
        }
        result
    }

    fn same_prompt(a: &ConversationMessage, b: &ConversationMessage) -> bool {
        matches!((a, b), (ConversationMessage::Chat(a), ConversationMessage::Chat(b)) if a.content == b.content)
    }

    fn transcript_body(
        messages: &[ConversationMessage],
        crumb_present: bool,
    ) -> &[ConversationMessage] {
        let mut body = messages;
        if matches!(
            body.first(),
            Some(ConversationMessage::Chat(chat)) if chat.role == "system"
        ) {
            body = &body[1..];
        }
        if crumb_present
            && body.first().is_some_and(|message| {
                matches!(
                    message,
                    ConversationMessage::Chat(chat)
                        if chat.role == "user"
                            && zeroclaw_runtime::agent::history::is_history_trim_breadcrumb_text(
                                &chat.content
                            )
                )
            })
        {
            body = &body[1..];
        }
        body
    }

    fn split_turns(messages: &[ConversationMessage]) -> Vec<&[ConversationMessage]> {
        let mut turns = Vec::new();
        let mut start = None;
        for (index, message) in messages.iter().enumerate() {
            if zeroclaw_runtime::agent::is_turn_opening_user_message(message) {
                if let Some(turn_start) = start {
                    turns.push(&messages[turn_start..index]);
                }
                start = Some(index);
            }
        }
        if let Some(turn_start) = start {
            turns.push(&messages[turn_start..]);
        }
        turns
    }

    fn prompt_matches_live(client: &ConversationMessage, live: &ConversationMessage) -> bool {
        if Self::same_prompt(client, live) {
            return true;
        }
        let mut projected = client.clone();
        zeroclaw_runtime::agent::degrade_media_in_message(&mut projected);
        Self::same_prompt(&projected, live)
    }

    fn turn_answer(turn: &[ConversationMessage]) -> Option<&str> {
        turn.iter().rev().find_map(|message| match message {
            ConversationMessage::Chat(chat) if chat.role == "assistant" => {
                Some(chat.content.as_str())
            }
            _ => None,
        })
    }

    fn turn_tool_call_ids(turn: &[ConversationMessage]) -> Vec<&str> {
        let mut ids = Vec::new();
        for message in turn {
            if let ConversationMessage::AssistantToolCalls { tool_calls, .. } = message {
                ids.extend(tool_calls.iter().map(|call| call.id.as_str()));
            }
        }
        ids
    }

    fn live_tools_match_client(
        live: &[ConversationMessage],
        client: &[ConversationMessage],
    ) -> bool {
        Self::turn_tool_call_ids(live) == Self::turn_tool_call_ids(client)
    }

    fn turn_failed(turn: &[ConversationMessage]) -> bool {
        turn.iter().any(Self::is_failure_boundary)
    }

    fn prompt_matches_turn(live: &[ConversationMessage], client: &[ConversationMessage]) -> bool {
        match (live.first(), client.first()) {
            (Some(live_opening), Some(client_opening)) => {
                Self::prompt_matches_live(client_opening, live_opening)
            }
            _ => false,
        }
    }

    fn answers_compatible(live: &[ConversationMessage], client: &[ConversationMessage]) -> bool {
        match (Self::turn_answer(live), Self::turn_answer(client)) {
            (Some(live_answer), Some(client_answer)) if live_answer == client_answer => true,
            (Some(live_answer), _)
                if Self::turn_failed(client)
                    && live_answer
                        == zeroclaw_runtime::i18n::get_required_cli_string("turn-failed") =>
            {
                true
            }
            (Some(_), Some(_)) => false,
            _ => true,
        }
    }

    fn live_prompt_is_unique(
        live_turns: &[&[ConversationMessage]],
        live_turn: &[ConversationMessage],
    ) -> bool {
        live_turns
            .iter()
            .filter(|other| Self::prompt_matches_turn(other, live_turn))
            .count()
            == 1
    }

    fn matching_client_turn(
        live_turn: &[ConversationMessage],
        candidates: &[&[ConversationMessage]],
        require_answer: bool,
    ) -> Option<usize> {
        let prompt_matches: Vec<usize> = candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| Self::prompt_matches_turn(live_turn, candidate))
            .map(|(index, _)| index)
            .collect();
        // Same-second retries can share a prompt and final answer. Prefer an
        // exact tool-call match, including a direct answer with no calls.
        // Fall back to prompt matches only when live history no longer carries
        // the tool rows that the stored client turn still has.
        let tool_matches: Vec<usize> = prompt_matches
            .iter()
            .copied()
            .filter(|&index| Self::live_tools_match_client(live_turn, candidates[index]))
            .collect();
        let eligible = if tool_matches.is_empty() {
            prompt_matches
        } else {
            tool_matches
        };
        if eligible.len() == 1 && !require_answer {
            return eligible.first().copied();
        }
        eligible
            .iter()
            .copied()
            .find(|&index| {
                matches!(
                    (
                        Self::turn_answer(live_turn),
                        Self::turn_answer(candidates[index])
                    ),
                    (Some(live_answer), Some(client_answer)) if live_answer == client_answer
                )
            })
            .or_else(|| {
                eligible
                    .iter()
                    .copied()
                    .find(|&index| Self::answers_compatible(live_turn, candidates[index]))
            })
    }

    fn retain_live_pending_turns(
        pending: &[ConversationMessage],
        live_messages: &[ConversationMessage],
    ) -> Vec<ConversationMessage> {
        let live_turns = Self::split_turns(live_messages);
        let pending_turns = Self::split_turns(pending);
        pending_turns
            .iter()
            .copied()
            .filter(|pending_turn| {
                live_turns.iter().any(|live_turn| {
                    if !Self::prompt_matches_turn(live_turn, pending_turn) {
                        return false;
                    }
                    let exact_tools = Self::live_tools_match_client(live_turn, pending_turn);
                    let any_exact = pending_turns.iter().any(|other| {
                        Self::prompt_matches_turn(live_turn, other)
                            && Self::live_tools_match_client(live_turn, other)
                    });
                    (exact_tools || !any_exact)
                        && (Self::live_prompt_is_unique(&live_turns, live_turn)
                            || Self::answers_compatible(live_turn, pending_turn))
                })
            })
            .flatten()
            .cloned()
            .collect()
    }

    fn project_retained_transcript(
        crumb: Option<ConversationMessage>,
        stored: Vec<ConversationMessage>,
        live_messages: &[ConversationMessage],
        pending: &[ConversationMessage],
    ) -> anyhow::Result<Vec<ConversationMessage>> {
        let stored_turns = Self::split_turns(Self::transcript_body(&stored, crumb.is_some()));
        let pending_turns = Self::split_turns(pending);
        let mut candidates = stored_turns
            .into_iter()
            .chain(pending_turns)
            .collect::<Vec<_>>();
        let mut kept = Vec::new();
        let live_turns = Self::split_turns(live_messages);
        for live_turn in &live_turns {
            let require_answer = !Self::live_prompt_is_unique(&live_turns, live_turn);
            let index = Self::matching_client_turn(live_turn, &candidates, require_answer)
                .ok_or_else(|| anyhow::Error::msg("incomplete retained ACP transcript"))?;
            kept.extend(candidates[index].iter().cloned());
            candidates.drain(..=index);
        }
        Ok(crumb.into_iter().chain(kept).collect())
    }

    fn persist_result(
        persisted: Result<anyhow::Result<()>, tokio::task::JoinError>,
    ) -> Result<(), String> {
        let error = match persisted {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(join) => Some(join.to_string()),
        };
        match error {
            None => Ok(()),
            Some(detail) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_category(::zeroclaw_log::EventCategory::Channel)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "error": detail,
                        })),
                    "Failed to persist turn; session continues in memory"
                );
                Err(detail)
            }
        }
    }

    /// Durably replace the ACP session store's transcript and breadcrumb flag
    /// with the agent's own authoritative post-turn state, as one atomic pair.
    /// Takes an owned store handle rather than `&self` so terminal persistence
    /// can run inside the per-session turn task while it still holds the
    /// session lock. That ordering is what lets `session/close` and
    /// `session/stop` — which await the same lock — observe the committed
    /// terminal transcript before they return and before the session can be
    /// reloaded from stale rows.
    ///
    /// A delta-append here would leave stale durable rows whenever the live
    /// agent had already trimmed older turns before this turn was cancelled or
    /// failed: the next `session/load` would then resurrect turns the client
    /// was told had been discarded. Replacing the whole transcript and its
    /// breadcrumb together — mirroring the RPC ACP bridge's
    /// `replace_messages_and_breadcrumb` counterpart — keeps the durable state
    /// and the live agent's committed history in agreement.
    ///
    /// Best-effort: a store error is logged while the live session continues
    /// in memory. Shared by the successful, failed, and cancelled turn paths.
    /// Returns `Ok(())` when the rows were committed, and `Err(detail)` when
    /// the SQLite replace or its blocking task failed, so callers enforcing the
    /// failed/cancelled durability contract can surface the loss instead of
    /// reporting a clean terminal result.
    async fn replace_transcript(
        store: Option<Arc<AcpSessionStore>>,
        session_id: String,
        full_history: Vec<ConversationMessage>,
        trim_breadcrumb: bool,
    ) -> Result<(), String> {
        let Some(store) = store else {
            return Ok(());
        };
        let persisted = tokio::task::spawn_blocking(move || {
            store.replace_messages_and_breadcrumb(&session_id, &full_history, trim_breadcrumb)
        })
        .await;
        Self::persist_result(persisted)
    }

    fn prompt_result(session_id: String, stop_reason: &'static str, text: String) -> Value {
        serde_json::json!({
            "sessionId": session_id,
            "stopReason": stop_reason,
            "content": text,
        })
    }

    fn prompt_result_with_meta(
        session_id: String,
        stop_reason: &'static str,
        text: String,
        zeroclaw_meta: Value,
    ) -> Value {
        serde_json::json!({
            "sessionId": session_id,
            "stopReason": stop_reason,
            "content": text,
            "_meta": {
                "zeroclaw": zeroclaw_meta,
            }
        })
    }

    fn safeguard_fallback_notification(
        session_id: &str,
        notice: Option<&SafeguardFallbackNotice>,
    ) -> Option<JsonRpcNotification> {
        let display = SafeguardFallbackDisplay::from_notice(notice)?;
        Some(JsonRpcNotification {
            jsonrpc: "2.0",
            method: "_zeroclaw/safeguard_fallback",
            params: serde_json::json!({
                "sessionId": session_id,
                "fallbackKind": display.fallback_kind.as_str(),
                "requestedModel": display.requested_model,
                "servedModel": display.served_model,
            }),
        })
    }

    fn cancelled_prompt_result(session_id: String, accumulated_text: &str) -> Value {
        let marker = zeroclaw_runtime::i18n::get_required_cli_string("turn-cancelled-client-rpc");
        let content = if accumulated_text.is_empty() {
            marker
        } else {
            format!("{accumulated_text}\n\n{marker}")
        };
        Self::prompt_result(session_id, "cancelled", content)
    }

    fn turn_cancelled_notification(session_id: &str) -> JsonRpcNotification {
        let marker = zeroclaw_runtime::i18n::get_required_cli_string("turn-cancelled-client-rpc");
        JsonRpcNotification {
            jsonrpc: "2.0",
            method: "session/update",
            params: serde_json::json!({
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": format!("turn-cancelled-{session_id}"),
                    "name": "turn-cancelled",
                    "title": "turn-cancelled",
                    "kind": "think",
                    "status": "completed",
                    "content": [{
                        "type": "content",
                        "content": { "type": "text", "text": marker }
                    }]
                }
            }),
        }
    }

    /// Join prompt parts into a string. When `workspace_dir` is set, ACP
    /// `resource.blob` parts are materialized under `{workspace}/uploads/`.
    fn materialize_prompt(
        params: &Value,
        workspace_dir: Option<&Path>,
    ) -> std::result::Result<String, RpcError> {
        match params.get("prompt") {
            Some(Value::String(s)) => Ok(s.clone()),
            Some(Value::Array(arr)) => {
                // Stage: validate every embedded blob (decode + size cap) before
                // writing any, so an invalid later part cannot leave earlier parts
                // already materialized in uploads/.
                for part in arr {
                    if let Some(blob) = part
                        .get("resource")
                        .and_then(|res| res.get("blob"))
                        .and_then(|v| v.as_str())
                    {
                        if workspace_dir.is_none() {
                            return Err(RpcError {
                                code: INVALID_PARAMS,
                                message: "resource.blob requires an active session workspace"
                                    .to_string(),
                                data: None,
                            });
                        }
                        acp_embedded::decode_embedded_blob(blob).map_err(|e| RpcError {
                            code: INVALID_PARAMS,
                            message: e.0,
                            data: None,
                        })?;
                    }
                }

                let mut joined = String::new();
                for part in arr {
                    let mut added = false;
                    if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                        if !joined.is_empty() {
                            joined.push_str("\n\n");
                        }
                        joined.push_str(text);
                        added = true;
                    }
                    // Support ACP resource blocks for @-notation file attachments
                    // (clients send {"type":"resource","resource":{"uri":"...","text":"..."}})
                    // and embedded binary context via `resource.blob` (base64).
                    if let Some(res) = part.get("resource") {
                        if let Some(text) = res.get("text").and_then(|v| v.as_str()) {
                            if added || !joined.is_empty() {
                                joined.push_str("\n\n");
                            }
                            joined.push_str(text);
                            added = true;
                        }
                        if let Some(blob) = res.get("blob").and_then(|v| v.as_str()) {
                            let Some(ws) = workspace_dir else {
                                return Err(RpcError {
                                    code: INVALID_PARAMS,
                                    message: "resource.blob requires an active session workspace"
                                        .to_string(),
                                    data: None,
                                });
                            };
                            let uri = res.get("uri").and_then(|v| v.as_str());
                            let mime = res.get("mimeType").and_then(|v| v.as_str());
                            let materialized =
                                acp_embedded::materialize_resource_blob(ws, uri, mime, blob)
                                    .map_err(|e| RpcError {
                                        code: INVALID_PARAMS,
                                        message: e.0,
                                        data: None,
                                    })?;
                            if added || !joined.is_empty() {
                                joined.push_str("\n\n");
                            }
                            joined.push_str(&materialized.marker);
                        }
                    }
                }
                if joined.is_empty() {
                    return Err(RpcError {
                        code: INVALID_PARAMS,
                        message: "Parameter 'prompt' array must contain at least one text part"
                            .to_string(),
                        data: None,
                    });
                }
                Ok(joined)
            }
            _ => Err(RpcError {
                code: INVALID_PARAMS,
                message: "Missing required parameter: prompt (must be string or array of parts)"
                    .to_string(),
                data: None,
            }),
        }
    }

    async fn handle_session_stop(&self, params: &Value) -> RpcResult {
        let session_id = params
            .get("sessionId")
            .or_else(|| params.get("session_id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| RpcError {
                code: INVALID_PARAMS,
                message: "Missing required parameter: sessionId".to_string(),
                data: None,
            })?;

        // Cancel any in-flight or queued turn before removing the map entry, so a
        // prompt admitted but still parked behind the finalization gate is stopped
        // rather than left to run after this `session/stop` returns (parity with
        // `session/close`).
        let token = self
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops")
            .get(session_id)
            .cloned();
        if let Some(token) = token {
            token.cancel();
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Channel)
                    .with_attrs(::serde_json::json!({"session_id": session_id})),
                "ACP session/stop: cancelled active turn"
            );
        }

        // Same lifecycle guard as `session/close`: wait out an admitted prompt
        // that holds the finalization gate — including one whose turn task is
        // spawned but has not yet acquired the session lock — so stop cannot
        // return before that task has persisted its terminal outcome.
        let finalize_gate = self.session_gate(session_id);
        let finalize_guard = finalize_gate.lock().await;

        let session_arc = {
            let mut sessions = self.sessions.lock().await;
            match sessions.remove(session_id) {
                Some(arc) => arc,
                None => {
                    // `session_gate` created the entry on a miss, so release it
                    // the same way a rejected restore does. Both owners we
                    // added (guard + Arc clone) must be gone before reclaim.
                    drop(finalize_guard);
                    drop(finalize_gate);
                    self.reclaim_session_gate(session_id);
                    return Err(RpcError {
                        code: SESSION_NOT_FOUND,
                        message: format!("Session not found: {session_id}"),
                        data: None,
                    });
                }
            }
        };

        // Wait for any in-flight prompt turn to finish before cleaning up.
        // The inner lock is held by the turn task; this blocks until it drops.
        let session = session_arc.session.lock().await;
        let agent_alias = session_arc.agent_alias.to_string();
        let model_provider = session.model_provider.clone();
        let model = session.model.clone();
        self.unregister_session_channel_if_owned(session_id, &session.agent);
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Complete)
                .with_category(::zeroclaw_log::EventCategory::Channel)
                .with_outcome(::zeroclaw_log::EventOutcome::Success)
                .with_attrs(::serde_json::json!({
                    "session_id": session_id,
                    "agent_alias": agent_alias,
                    "model_provider": model_provider,
                    "model": model,
                })),
            "ACP session stopped"
        );
        drop(session);
        // Same claim-release ordering as `session/close`: drop the lease
        // before unlocking the gate so a same-connection restore cannot
        // reuse the claim and then lose it.
        #[cfg(test)]
        self.lifecycle.wait_claim_release_barrier().await;
        self.release_session_claim(session_id);
        // Both owners we added (guard + Arc clone) must be gone before
        // reclamation: `reclaim_session_gate` only removes entries the map
        // solely owns.
        drop(finalize_guard);
        drop(finalize_gate);
        self.reclaim_session_gate(session_id);
        Ok(serde_json::json!({
            "sessionId": session_id,
            "stopped": true,
        }))
    }

    async fn handle_session_cancel(&self, params: &Value) -> RpcResult {
        let session_id = params
            .get("sessionId")
            .or_else(|| params.get("session_id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| RpcError {
                code: INVALID_PARAMS,
                message: "Missing required parameter: sessionId".to_string(),
                data: None,
            })?;

        let token = self
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops")
            .get(session_id)
            .cloned();

        if let Some(token) = token {
            token.cancel();
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Channel)
                    .with_attrs(::serde_json::json!({"session_id": session_id})),
                "ACP session/cancel: fired cancel token for active turn"
            );
        }

        Ok(serde_json::json!({}))
    }

    async fn handle_session_event(&self, params: &Value) -> RpcResult {
        let session_id = params
            .get("sessionId")
            .or_else(|| params.get("session_id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| RpcError {
                code: INVALID_PARAMS,
                message: "Missing required parameter: sessionId".to_string(),
                data: None,
            })?
            .to_string();

        let event_type = params
            .get("type")
            .or_else(|| params.get("update").and_then(|u| u.get("sessionUpdate")))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();

        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_category(::zeroclaw_log::EventCategory::Channel)
                .with_attrs(
                    ::serde_json::json!({"event_type": event_type, "session_id": session_id})
                ),
            "Received session update (type=) for session"
        );

        let session_arc = {
            let sessions = self.sessions.lock().await;
            sessions.get(&session_id).cloned()
        };

        if let Some(session_arc) = session_arc {
            // Best-effort last_active update. If the inner lock is held by an
            // active turn, skip it — the turn itself updates last_active on completion.
            if let Ok(mut session) = session_arc.session.try_lock() {
                session.last_active = Instant::now();
            }
            Ok(serde_json::json!({
                "sessionId": session_id,
                "type": event_type,
                "status": "processed"
            }))
        } else {
            Err(RpcError {
                code: SESSION_NOT_FOUND,
                message: format!("Session not found: {session_id}"),
                data: None,
            })
        }
    }

    /// Return a steering response to the gateway socket that owns the request.
    pub async fn gateway_steer(&self, params: &Value, id: Value) -> JsonRpcResponse {
        match self.handle_session_steer(params).await {
            Ok(result) => JsonRpcResponse {
                jsonrpc: "2.0",
                result: Some(result),
                error: None,
                id,
            },
            Err(error) => {
                let data = error.wire_data();
                JsonRpcResponse {
                    jsonrpc: "2.0",
                    result: None,
                    error: Some(JsonRpcError {
                        code: error.code,
                        message: error.message,
                        data,
                    }),
                    id,
                }
            }
        }
    }

    async fn handle_session_steer(&self, params: &Value) -> RpcResult {
        let session_id = params
            .get("sessionId")
            .or_else(|| params.get("session_id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| RpcError {
                code: INVALID_PARAMS,
                message: "Missing required parameter: sessionId".to_string(),
                data: None,
            })?;

        let content = params.get("content").and_then(|v| v.as_str()).unwrap_or("");
        if content.is_empty() {
            return Err(RpcError {
                code: INVALID_PARAMS,
                message: "Message content cannot be empty".to_string(),
                data: Some(serde_json::json!({ "code": "EMPTY_CONTENT" })),
            });
        }

        {
            let sessions = self.sessions.lock().await;
            if !sessions.contains_key(session_id) {
                return Err(RpcError {
                    code: SESSION_NOT_FOUND,
                    message: format!("Session not found: {session_id}"),
                    data: None,
                });
            }
        }

        let tx = self
            .steering_senders
            .lock()
            .expect("steering_senders lock poisoned — invariant: all guarded critical sections are short, infallible HashMap ops")
            .get(session_id)
            .cloned();

        let Some(tx) = tx else {
            return Err(RpcError {
                code: INVALID_PARAMS,
                message: "Running turn is no longer accepting steering messages".to_string(),
                data: Some(serde_json::json!({ "code": "STEERING_CLOSED" })),
            });
        };

        let steering_input = SteeringInput::new(content.to_string()).with_ingress(IngressContext {
            message_id: None,
            source_class: SourceClass::External,
            sender: None,
            transport: Transport::Gateway,
            trust: TrustClass::Untrusted,
            origin: TurnOrigin::Interactive,
            internal_principal: None,
            thread_ts: None,
        });

        match tx.try_send(steering_input) {
            Ok(()) => Ok(serde_json::json!({ "accepted": true })),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => Err(RpcError {
                code: SESSION_BUSY,
                message: "Steering queue is full for the running turn".to_string(),
                data: Some(serde_json::json!({ "code": "STEERING_QUEUE_FULL" })),
            }),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => Err(RpcError {
                code: INVALID_PARAMS,
                message: "Running turn is no longer accepting steering messages".to_string(),
                data: Some(serde_json::json!({ "code": "STEERING_CLOSED" })),
            }),
        }
    }

    // ── I/O helpers ──────────────────────────────────────────────

    async fn write_result(&self, id: Value, result: Value) {
        let response = JsonRpcResponse {
            jsonrpc: "2.0",
            result: Some(result),
            error: None,
            id,
        };
        self.write_json(&response).await;
    }

    async fn write_error(&self, id: Value, code: i32, message: &str) {
        self.write_error_with_data(id, code, message, None).await;
    }

    async fn write_error_with_data(
        &self,
        id: Value,
        code: i32,
        message: &str,
        data: Option<Value>,
    ) {
        let response = JsonRpcResponse {
            jsonrpc: "2.0",
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.to_string(),
                data,
            }),
            id,
        };
        self.write_json(&response).await;
    }

    async fn write_notification(&self, notification: &JsonRpcNotification) {
        self.write_json(notification).await;
    }

    async fn persist_turn_plan(
        &self,
        session_id: &str,
        session_arc: &LiveSession,
        entries: Vec<PlanEntry>,
    ) {
        let Some(store) = &self.store else {
            return;
        };
        let write_result =
            write_plan_to_acp_store(store.clone(), session_id.to_string(), entries).await;
        let should_notify = {
            let mut session = session_arc.session.lock().await;
            session.record_plan_write_result(write_result.is_ok())
        };
        if let Err(failure) = write_result {
            log_plan_persistence_failure(session_id, &failure);
            if should_notify {
                let notification = plan_persistence_notification(session_id, failure.operation);
                self.write_notification(&notification).await;
            }
        }
    }

    async fn write_json<T: Serialize>(&self, value: &T) {
        match serde_json::to_string(value) {
            Ok(json) => {
                if !self.rpc.send_raw(json).await {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_category(::zeroclaw_log::EventCategory::Channel)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                        "ACP writer task closed; dropping outbound message"
                    );
                }
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_category(::zeroclaw_log::EventCategory::Channel)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "Failed to serialize JSON-RPC message"
                );
            }
        }
    }
}

/// Single writer task that owns stdout. All outbound JSON-RPC messages flow
/// through here, so concurrent notifications and outbound requests don't
/// interleave bytes.
async fn writer_task(mut rx: mpsc::Receiver<String>) {
    let mut stdout = tokio::io::stdout();
    while let Some(line) = rx.recv().await {
        if let Err(e) = stdout.write_all(line.as_bytes()).await {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_category(::zeroclaw_log::EventCategory::Channel)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "Failed to write to stdout"
            );
            continue;
        }
        if let Err(e) = stdout.write_all(b"\n").await {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_category(::zeroclaw_log::EventCategory::Channel)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "Failed to write newline to stdout"
            );
            continue;
        }
        if let Err(e) = stdout.flush().await {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_category(::zeroclaw_log::EventCategory::Channel)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "Failed to flush stdout"
            );
        }
    }
}

fn to_acp_raw_input(name: &str, args: &Value) -> Value {
    match name {
        "file_edit" => {
            let path = args.get("path").cloned().unwrap_or(Value::Null);
            let old_text = args.get("old_string").cloned().unwrap_or(Value::Null);
            let new_text = args.get("new_string").cloned().unwrap_or(Value::Null);
            serde_json::json!({ "path": path, "oldText": old_text, "newText": new_text })
        }
        // Keep write arguments as input, not an ACP creation diff. There is no
        // oldText evidence, even when replaying a successfully completed call.
        "file_write" => args.clone(),
        _ => args.clone(),
    }
}

fn to_acp_content(name: &str, args: &Value) -> Value {
    match name {
        "file_edit" => {
            let path = args.get("path").cloned().unwrap_or(Value::Null);
            let old_text = args.get("old_string").cloned().unwrap_or(Value::Null);
            let new_text = args.get("new_string").cloned().unwrap_or(Value::Null);
            serde_json::json!([{ "type": "diff", "path": path, "oldText": old_text, "newText": new_text }])
        }
        "file_write" => serde_json::json!([]),
        _ => serde_json::json!([]),
    }
}

/// Build ACP `tool_call_update.content` with an embedded `resource`+`blob` for a
/// delivered file, driven by the typed [`ToolArtifact`] carried on the event.
///
/// The path/uri/mime come from structured metadata, never from parsing `output`,
/// so a crafted filename can no longer forge the delivered path. Returns `None`
/// to fall back to text-only content (no artifact, wrong tool, IO error, or the
/// defense-in-depth re-check failed).
fn deliver_file_tool_result_content(
    name: &str,
    output: &str,
    artifact: Option<&ToolArtifact>,
) -> Option<Value> {
    if name != "deliver_file" {
        return None;
    }
    let artifact = artifact?;
    let path = &artifact.path;
    if path.is_empty() {
        return None;
    }
    // Defense-in-depth: `deliver_file` already validated and size-capped the
    // path, but we re-read it here. Open the materialized artifact once beneath its
    // parent directory handle and bounded-read at most MAX_DELIVER_FILE_BYTES + 1
    // from that single handle (no-follow), so a workspace writer that grows or
    // replaces the content-addressed file between the tool's write and this read
    // can never load an unbounded blob into memory, and a replacement symlink is
    // refused, not followed. On any mismatch, fall back to text-only content.
    let bytes = zeroclaw_runtime::tools::read_delivered_artifact_bounded(Path::new(path)).ok()?;
    // The typed `uri` is a content hash the tool computed over the same file. Recompute
    // it from the bytes we just read and require an exact match: if the file was swapped
    // between the tool's validation and this read, the hash differs and we fall back to
    // text-only rather than embedding unexpected content. This binds the embedded bytes
    // to what `deliver_file` actually vetted.
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    let expected_uri = zeroclaw_runtime::tools::attachment_deliver_uri(
        &acp_embedded::content_hash_name(&bytes, ext),
    );
    if artifact.uri != expected_uri {
        return None;
    }
    let blob = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes);
    let uri = artifact.uri.clone();
    let mime_type = artifact.mime.clone();
    Some(serde_json::json!([
        {
            "type": "content",
            "content": {
                "type": "text",
                "text": output
            }
        },
        {
            "type": "content",
            "content": {
                "type": "resource",
                "resource": {
                    "uri": uri,
                    "mimeType": mime_type,
                    "blob": blob
                }
            }
        }
    ]))
}

fn map_tool_kind(name: &str) -> &'static str {
    match name {
        "ask_user" | "calculator" | "claude_code" | "claude_code_runner" | "codex_cli"
        | "composio" | "delegate" | "escalate_to_human" | "execute_pipeline" | "jira"
        | "llm_task" | "opencode_cli" | "schedule" | "security_ops" | "shell" | "sop_advance"
        | "sop_approve" | "sop_execute" | "vi_verify" => "execute",
        "backup" | "browser_open" | "canvas" | "cloud_ops" | "file_edit" | "file_write"
        | "memory_export" | "memory_store" | "report_template" => "edit",
        "cron_add" | "poll" | "reaction" => "edit",
        "memory_forget" | "memory_purge" => "delete",
        // ACP clients often treat `read`/`search`/`fetch` calls as noisy
        // background context gathering and keep their content collapsed. These
        // ZeroClaw tools return user-visible text, so use `other` to keep the
        // result content surfaced consistently across clients.
        "content_search" | "discord_search" | "glob_search" | "knowledge" | "search"
        | "tool_search" | "web_search_tool" => "other",
        "browser"
        | "browser_delegate"
        | "cloud_patterns"
        | "data_management"
        | "deliver_file"
        | "file_read"
        | "git_operations"
        | "google_workspace"
        | "hardware_board_info"
        | "hardware_memory_map"
        | "hardware_memory_read"
        | "image_info"
        | "read_image"
        | "linkedin"
        | "microsoft365"
        | "model_routing_config"
        | "model_switch"
        | "project_intel"
        | "proxy_config"
        | "read_skill"
        | "sessions_history"
        | "sessions_list"
        | "sop_list"
        | "sop_status"
        | "text_browser"
        | "weather"
        | "workspace" => "other",
        "cron_list" | "cron_runs" | "memory_recall" => "other",
        "http_request" | "web_fetch" => "other",
        "image_gen" => "other",
        "cron_remove" => "delete",
        "cron_run" => "execute",
        "sessions_send" => "execute",
        _ => "other",
    }
}

/// Ordered, awaited durable write for one `TurnEvent::Usage`.
///
/// The ACP drain loop is sequential, so awaiting here preserves event order
/// (accepted `Some` followed by accepted `None` clears) and guarantees
/// completion before the prompt result. Rejected billing telemetry never
/// touches the store; failures are best-effort WARN logs.
async fn persist_acp_usage_snapshot_ordered(
    store: &Arc<AcpSessionStore>,
    session_id: &str,
    input_tokens: Option<u64>,
    accepted: bool,
) {
    let store = Arc::clone(store);
    let sid = session_id.to_string();
    let persisted = tokio::task::spawn_blocking(move || {
        store.persist_usage_snapshot(&sid, input_tokens, accepted)
    })
    .await;
    let error = match persisted {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e.to_string()),
        Err(join) => Some(join.to_string()),
    };
    if let Some(error) = error {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Write,)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "input_tokens": input_tokens,
                    "accepted": accepted,
                    "error": error,
                })),
            "Failed to persist ACP session token_count"
        );
    }
}

/// ACP `title` is what clients render as the tool call. The tool name is a
/// poor label for `shell`: the command is what the tool is doing.
const ACP_TOOL_TITLE_MAX_CHARS: usize = 160;

fn acp_tool_title(name: &str, args: &Value) -> String {
    let descriptive = match name {
        "shell" => args.get("command").and_then(Value::as_str),
        _ => None,
    };
    match descriptive
        .map(str::trim)
        .filter(|command| !command.is_empty())
    {
        Some(command) => truncate_acp_title(&collapse_title_whitespace(command)),
        None => name.to_string(),
    }
}

fn collapse_title_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_acp_title(text: &str) -> String {
    if text.chars().count() <= ACP_TOOL_TITLE_MAX_CHARS {
        return text.to_string();
    }
    let keep = ACP_TOOL_TITLE_MAX_CHARS.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

#[derive(Debug, Clone)]
struct PlanPersistenceFailure {
    operation: PlanPersistenceOperation,
    error: String,
}

fn map_plan_task_result<T>(
    operation: PlanPersistenceOperation,
    result: std::result::Result<anyhow::Result<T>, tokio::task::JoinError>,
) -> std::result::Result<T, PlanPersistenceFailure> {
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(PlanPersistenceFailure {
            operation,
            error: error.to_string(),
        }),
        Err(join) => Err(PlanPersistenceFailure {
            operation,
            error: join.to_string(),
        }),
    }
}

async fn load_plan_from_acp_store(
    store: Arc<AcpSessionStore>,
    session_id: String,
) -> std::result::Result<Vec<PlanEntry>, PlanPersistenceFailure> {
    let result = tokio::task::spawn_blocking(move || store.get_plan(&session_id)).await;
    map_plan_task_result(PlanPersistenceOperation::Load, result)
}

async fn write_plan_to_acp_store(
    store: Arc<AcpSessionStore>,
    session_id: String,
    entries: Vec<PlanEntry>,
) -> std::result::Result<(), PlanPersistenceFailure> {
    let result = tokio::task::spawn_blocking(move || store.set_plan(&session_id, &entries)).await;
    map_plan_task_result(PlanPersistenceOperation::Write, result)
}

fn log_plan_persistence_failure(session_id: &str, failure: &PlanPersistenceFailure) {
    let action = match failure.operation {
        PlanPersistenceOperation::Load => ::zeroclaw_log::Action::Read,
        PlanPersistenceOperation::Write => ::zeroclaw_log::Action::Write,
    };
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), action)
            .with_category(::zeroclaw_log::EventCategory::Channel)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({
                "session_id": session_id,
                "operation": failure.operation,
                "error": failure.error,
            })),
        "TodoWrite plan persistence unavailable"
    );
}

fn plan_persistence_notification(
    session_id: &str,
    operation: PlanPersistenceOperation,
) -> JsonRpcNotification {
    JsonRpcNotification {
        jsonrpc: "2.0",
        method: "_zeroclaw/plan_persistence",
        params: serde_json::json!({
            "sessionId": session_id,
            "operation": operation,
            "status": PlanPersistenceStatus::Unavailable,
        }),
    }
}

fn notification_for_turn_event(session_id: &str, event: &TurnEvent) -> Option<JsonRpcNotification> {
    notification_for_turn_event_titled(session_id, event, None)
}

fn notification_for_turn_event_titled(
    session_id: &str,
    event: &TurnEvent,
    remembered_title: Option<&str>,
) -> Option<JsonRpcNotification> {
    Some(match event {
        TurnEvent::Chunk { delta } => JsonRpcNotification {
            jsonrpc: "2.0",
            method: "session/update",
            params: serde_json::json!({
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {
                        "type": "text",
                        "text": delta
                    }
                }
            }),
        },
        TurnEvent::ToolCall { id, name, args } => {
            let acp_content = to_acp_content(name, args);
            let mut update = serde_json::json!({
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "name": name,
                "title": acp_tool_title(name, args),
                "kind": map_tool_kind(name),
                "rawInput": to_acp_raw_input(name, args),
                "status": "pending"
            });
            if acp_content
                .as_array()
                .is_some_and(|items| !items.is_empty())
            {
                update["content"] = acp_content;
            }
            JsonRpcNotification {
                jsonrpc: "2.0",
                method: "session/update",
                params: serde_json::json!({
                    "sessionId": session_id,
                    "update": update
                }),
            }
        }
        TurnEvent::ToolResult {
            id,
            name,
            output,
            artifact,
        } => {
            let embedded = deliver_file_tool_result_content(name, output, artifact.as_ref());
            // A `deliver_file` result that carried an artifact but could not be
            // embedded (metadata/read/size/hash failure) is a FAILED delivery, not a
            // silently completed update with the attachment missing.
            let delivery_failed =
                name == "deliver_file" && artifact.is_some() && embedded.is_none();
            let content = embedded.unwrap_or_else(|| {
                serde_json::json!([{
                    "type": "content",
                    "content": {
                        "type": "text",
                        "text": output
                    }
                }])
            });
            // `deliver_file` carries a caller-supplied chat label in its typed
            // artifact; surface it as the standard ACP `title` so the client can
            // render a human-readable name for the delivered file. Otherwise
            // restate the title from the matching `tool_call` (the shell
            // command, not the tool name). A bare tool name is only the
            // fallback when neither is available.
            let title = artifact
                .as_ref()
                .filter(|_| name == "deliver_file")
                .map(|a| a.title.clone())
                .filter(|t| !t.is_empty())
                .or_else(|| {
                    remembered_title
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| name.to_string());
            let status = if delivery_failed {
                "failed"
            } else {
                "completed"
            };
            JsonRpcNotification {
                jsonrpc: "2.0",
                method: "session/update",
                params: serde_json::json!({
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": id,
                        "name": name,
                        "title": title,
                        "kind": map_tool_kind(name),
                        "status": status,
                        "rawOutput": output,
                        "body": output,
                        "content": content
                    }
                }),
            }
        }
        TurnEvent::Thinking { delta } => JsonRpcNotification {
            jsonrpc: "2.0",
            method: "session/update",
            params: serde_json::json!({
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {
                        "type": "text",
                        "text": delta
                    }
                }
            }),
        },
        TurnEvent::ApprovalRequest { .. } => return None,
        TurnEvent::HistoryTrimmed {
            dropped_messages,
            dropped_turns,
            kept_turns,
            reason,
            token_budget,
            tokens_before,
            tokens_after,
            tokens_before_source,
            tokens_after_source,
            unsatisfiable_floor,
            retained_context: _,
        } => {
            let mut params = serde_json::json!({
                "sessionId": session_id,
                "droppedMessages": dropped_messages,
                "droppedTurns": dropped_turns,
                "keptTurns": kept_turns,
                "reason": reason,
            });
            if let Some(token_budget) = token_budget {
                params["tokenBudget"] = (*token_budget).into();
            }
            if let Some(tokens_before) = tokens_before {
                params["tokensBefore"] = (*tokens_before).into();
            }
            if let Some(tokens_after) = tokens_after {
                params["tokensAfter"] = (*tokens_after).into();
            }
            if let Some(tokens_before_source) = tokens_before_source {
                params["tokensBeforeSource"] = tokens_before_source.as_str().into();
            }
            if let Some(tokens_after_source) = tokens_after_source {
                params["tokensAfterSource"] = tokens_after_source.as_str().into();
            }
            if let Some(unsatisfiable_floor) = unsatisfiable_floor {
                params["unsatisfiableFloor"] = (*unsatisfiable_floor).into();
            }
            JsonRpcNotification {
                jsonrpc: "2.0",
                // ACP's SessionUpdate union is closed. Custom notifications use
                // underscore-prefixed methods so clients can safely ignore them.
                method: "_zeroclaw/history_trimmed",
                params,
            }
        }
        TurnEvent::Plan { entries } => JsonRpcNotification {
            jsonrpc: "2.0",
            method: "session/update",
            params: serde_json::json!({
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "plan",
                    // PlanEntry serializes to the ACP-faithful
                    // { content, priority, status } shape (+ additive
                    // activeForm when present, which strict ACP clients
                    // ignore). Whole-list replace per the ACP plan spec.
                    "entries": entries,
                }
            }),
        },
        TurnEvent::BudgetWarning {
            current_usd,
            limit_usd,
            period,
        } => JsonRpcNotification {
            jsonrpc: "2.0",
            method: "_zeroclaw/budget_warning",
            params: serde_json::json!({
                "sessionId": session_id,
                "currentUsd": current_usd,
                "limitUsd": limit_usd,
                "period": period,
            }),
        },
        // ACP has no `session/update` shape for usage; the cost tracker records
        // it out-of-band. Keep this helper total even if a caller omits its
        // fast-path filter.
        TurnEvent::Usage { .. } => return None,
        _ => return None,
    })
}

fn history_notifications_for_message(
    session_id: &str,
    msg: &ConversationMessage,
    tool_titles: &mut HashMap<String, String>,
) -> Vec<JsonRpcNotification> {
    match msg {
        ConversationMessage::Chat(chat) => {
            // The durable failed-turn boundary projects to its localized
            // marker here, at the client replay boundary: the stored row is
            // a typed boundary, so a transcript persisted under one
            // locale replays with the current locale's `[turn failed]` text
            // instead of leaking the raw sentinel to the client.
            if AcpServer::is_failure_boundary(msg) {
                let localized = zeroclaw_runtime::i18n::get_required_cli_string("turn-failed");
                return vec![JsonRpcNotification {
                    jsonrpc: "2.0",
                    method: "session/update",
                    params: serde_json::json!({
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": localized }
                        }
                    }),
                }];
            }
            let update_type = match chat.role.as_str() {
                "user" => "user_message_chunk",
                "assistant" => "agent_message_chunk",
                _ => return vec![],
            };
            vec![JsonRpcNotification {
                jsonrpc: "2.0",
                method: "session/update",
                params: serde_json::json!({
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": update_type,
                        "content": { "type": "text", "text": &chat.content }
                    }
                }),
            }]
        }
        ConversationMessage::AssistantToolCalls {
            text, tool_calls, ..
        } => {
            let mut notifications = Vec::new();
            if let Some(t) = text
                && !t.is_empty()
            {
                notifications.push(JsonRpcNotification {
                    jsonrpc: "2.0",
                    method: "session/update",
                    params: serde_json::json!({
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": t }
                        }
                    }),
                });
            }
            for tc in tool_calls {
                let args: serde_json::Value =
                    serde_json::from_str(&tc.arguments).unwrap_or(serde_json::Value::Null);
                let title = acp_tool_title(&tc.name, &args);
                tool_titles.insert(tc.id.clone(), title.clone());
                let acp_content = to_acp_content(&tc.name, &args);
                let mut update = serde_json::json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": &tc.id,
                    "name": &tc.name,
                    "title": title,
                    "kind": map_tool_kind(&tc.name),
                    "rawInput": to_acp_raw_input(&tc.name, &args),
                    "status": "completed"
                });
                if acp_content
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
                {
                    update["content"] = acp_content;
                }
                notifications.push(JsonRpcNotification {
                    jsonrpc: "2.0",
                    method: "session/update",
                    params: serde_json::json!({
                        "sessionId": session_id,
                        "update": update
                    }),
                });
            }
            notifications
        }
        ConversationMessage::ToolResults(results) => results
            .iter()
            .map(|r| {
                let mut update = serde_json::json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": &r.tool_call_id,
                    "status": "completed",
                    "rawOutput": &r.content,
                    "body": &r.content,
                    "content": [{
                        "type": "content",
                        "content": { "type": "text", "text": &r.content }
                    }]
                });
                // Restate the call's title. A completion update that omits it
                // leaves clients that replace (rather than merge) showing the
                // tool name in place of the command.
                if let Some(title) = tool_titles.get(&r.tool_call_id) {
                    update["title"] = serde_json::Value::String(title.clone());
                }
                JsonRpcNotification {
                    jsonrpc: "2.0",
                    method: "session/update",
                    params: serde_json::json!({
                        "sessionId": session_id,
                        "update": update
                    }),
                }
            })
            .collect(),
    }
}

// ── Error helper ─────────────────────────────────────────────────

#[derive(Debug)]
struct RpcError {
    code: i32,
    message: String,
    /// Optional structured error data.
    ///
    /// - `Value::String(_)` is reserved for internal diagnostics (never sent
    ///   over the wire, read by [`Self::diagnostic`] for structured logs).
    /// - `Value::Object(_)` carries safe wire metadata (such as `code` on
    ///   steering failures) serialized as JSON-RPC `error.data`.
    data: Option<Value>,
}

impl RpcError {
    fn active_restore(session_id: &str, data: Option<Value>) -> Self {
        Self {
            code: INVALID_PARAMS,
            message: format!("Session already active: {session_id}. Call session/close first."),
            data,
        }
    }

    fn diagnostic(&self) -> &str {
        self.data
            .as_ref()
            .and_then(Value::as_str)
            .unwrap_or(&self.message)
    }

    fn wire_data(&self) -> Option<Value> {
        self.data.as_ref().filter(|v| v.is_object()).cloned()
    }
}

/// Keep the stable diagnostic used by logs separate from the localized text
/// exposed through the ACP JSON-RPC boundary.
fn acp_turn_failure(error: &anyhow::Error) -> (String, RpcError) {
    let diagnostic = error.to_string();
    let user_message = zeroclaw_runtime::agent::terminal_completion_error_message(error, None);
    (
        diagnostic.clone(),
        acp_turn_failure_from_parts(&diagnostic, user_message.as_deref()),
    )
}

fn acp_turn_failure_from_parts(diagnostic: &str, user_message: Option<&str>) -> RpcError {
    RpcError {
        code: INTERNAL_ERROR,
        message: user_message
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Agent turn failed: {diagnostic}")),
        data: Some(Value::String(diagnostic.to_owned())),
    }
}

/// Reclaims a finalization-gate entry a restore created but never got to use.
/// See [`AcpServer::restore_gate`].
struct RestoreGate<'a> {
    server: &'a AcpServer,
    session_id: String,
    armed: bool,
}

impl RestoreGate<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RestoreGate<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.server.reclaim_session_gate(&self.session_id);
        }
    }
}

/// Pins one session from admission until the request task finishes.
pub struct AcceptedAcpRequest {
    server: Arc<AcpServer>,
    session_id: String,
}

impl AcceptedAcpRequest {
    /// Forward a queued close or stop without keeping the socket input open.
    /// The dispatcher counts the spawned request before this reservation drops.
    pub async fn dispatch_queued(self, frame: &str) {
        self.server.process_line(frame.trim()).await;
    }
}

impl Drop for AcceptedAcpRequest {
    fn drop(&mut self) {
        self.server.inflight_requests.send_modify(|active| {
            if let Some(count) = active.get_mut(&self.session_id) {
                *count -= 1;
                if *count == 0 {
                    active.remove(&self.session_id);
                }
            }
        });
    }
}

impl Drop for AcpServer {
    fn drop(&mut self) {
        // Connection release is async and waits for in-flight prompts. Drop is
        // the safety net for tests and abandoned handles: leftover leases from
        // this owner must not pin a session after the last server Arc is gone.
        for session_id in self.release_owner_claims() {
            self.reclaim_session_gate(&session_id);
        }
    }
}

type RpcResult = std::result::Result<Value, RpcError>;

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use zeroclaw_api::model_provider::ToolCall;
    use zeroclaw_infra::acp_session_store::FAILURE_TURN_SENTINEL;

    fn valid_1x1_png() -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([255, 0, 0, 255]),
        ))
        .write_to(&mut bytes, image::ImageFormat::Png)
        .expect("test PNG encodes");
        bytes.into_inner()
    }

    struct RecordingNativeProvider {
        requests: Arc<parking_lot::Mutex<Vec<Vec<ChatMessage>>>>,
    }

    impl zeroclaw_api::attribution::Attributable for RecordingNativeProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "RecordingNativeProvider"
        }
    }

    #[async_trait]
    impl zeroclaw_api::model_provider::ModelProvider for RecordingNativeProvider {
        fn capabilities(&self) -> zeroclaw_api::model_provider::ProviderCapabilities {
            zeroclaw_api::model_provider::ProviderCapabilities {
                native_tool_calling: true,
                ..Default::default()
            }
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("recovered".to_string())
        }

        async fn chat(
            &self,
            request: zeroclaw_api::model_provider::ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<zeroclaw_api::model_provider::ChatResponse> {
            self.requests.lock().push(request.messages.to_vec());
            Ok(zeroclaw_api::model_provider::ChatResponse {
                text: Some("recovered".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    use zeroclaw_api::model_provider::ModelProvider;

    /// Like `RecordingNativeProvider` but advertises vision, so historical
    /// image markers are *retained* on the way to the provider instead of
    /// stripped by the text-only degrade path. A request recorded here
    /// genuinely carries whatever media the seed still contains, which makes
    /// the failed-media regressions discriminate: a resent rejected image
    /// shows up as a `[IMAGE:data:...]` part, a degraded one as the omission
    /// note only.
    struct RecordingVisionProvider {
        requests: Arc<parking_lot::Mutex<Vec<Vec<ChatMessage>>>>,
    }

    impl zeroclaw_api::attribution::Attributable for RecordingVisionProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "RecordingVisionProvider"
        }
    }

    #[async_trait]
    impl ModelProvider for RecordingVisionProvider {
        fn capabilities(&self) -> zeroclaw_api::model_provider::ProviderCapabilities {
            zeroclaw_api::model_provider::ProviderCapabilities {
                native_tool_calling: true,
                vision: true,
                ..Default::default()
            }
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("recovered".to_string())
        }

        async fn chat(
            &self,
            request: zeroclaw_api::model_provider::ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<zeroclaw_api::model_provider::ChatResponse> {
            self.requests.lock().push(request.messages.to_vec());
            Ok(zeroclaw_api::model_provider::ChatResponse {
                text: Some("recovered".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    #[test]
    fn usage_event_has_no_acp_notification() {
        let event = TurnEvent::Usage {
            input_tokens: Some(10),
            cached_input_tokens: Some(2),
            output_tokens: Some(3),
            cost_usd: Some(0.01),
            // This test asserts only that a Usage event produces no ACP
            // notification; the resolved context limits play no part in that
            // filtering, so the unresolved variant is the honest fixture here.
            context_token_budget: None,
            model_context_window: None,
            provider_ref: "stub".into(),
            model: "stub-model".into(),
            accepted: true,
            estimated_input_tokens: None,
        };

        assert!(notification_for_turn_event("session", &event).is_none());
    }

    #[tokio::test]
    async fn acp_usage_snapshots_persist_in_event_order_before_result() {
        // Accepted Some followed by accepted None must clear, not resurrect.
        // The ordered drain awaits each write, so the clear is durable before
        // the prompt result is returned and an immediate load/resume sees it.
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-acp-usage-order";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();

        persist_acp_usage_snapshot_ordered(&store, session_id, Some(1000), true).await;
        persist_acp_usage_snapshot_ordered(&store, session_id, None, true).await;

        assert_eq!(
            store.load_session(session_id).unwrap().unwrap().token_count,
            0,
            "accepted usage-less event must clear stale count immediately"
        );

        // Rejected billing telemetry must not touch the accepted snapshot.
        persist_acp_usage_snapshot_ordered(&store, session_id, Some(1000), true).await;
        persist_acp_usage_snapshot_ordered(&store, session_id, Some(5000), false).await;
        assert_eq!(
            store.load_session(session_id).unwrap().unwrap().token_count,
            1000,
            "rejected usage is billing-only"
        );
    }

    /// Boundary (persistence): a display estimate must never become a durable
    /// session token count. The ACP drain extracts `input_tokens` from the
    /// event — never `estimated_input_tokens` — so an accepted usage-less
    /// response clears the stale count instead of persisting the estimate.
    #[tokio::test]
    async fn estimated_usage_is_never_persisted_as_a_session_token_count() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-acp-estimate-not-persisted";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();

        // Establish a real measured count first.
        persist_acp_usage_snapshot_ordered(&store, session_id, Some(1000), true).await;
        assert_eq!(
            store.load_session(session_id).unwrap().unwrap().token_count,
            1000
        );

        // An accepted response where the provider reported nothing, but the
        // runtime formed a display estimate.
        let event = TurnEvent::Usage {
            input_tokens: None,
            cached_input_tokens: None,
            output_tokens: None,
            cost_usd: None,
            context_token_budget: Some(180_000),
            model_context_window: Some(200_000),
            provider_ref: "llamacpp.default".into(),
            model: "local-model".into(),
            accepted: true,
            estimated_input_tokens: Some(4_200),
        };

        // Mirror the drain's extraction: persistence reads the measured field.
        let TurnEvent::Usage {
            input_tokens,
            accepted,
            estimated_input_tokens,
            ..
        } = &event
        else {
            panic!("fixture must be a Usage event");
        };
        assert_eq!(
            *estimated_input_tokens,
            Some(4_200),
            "fixture must carry an estimate"
        );
        assert_eq!(
            *input_tokens, None,
            "the measured field must stay absent so persistence cannot store an estimate"
        );
        persist_acp_usage_snapshot_ordered(&store, session_id, *input_tokens, *accepted).await;

        assert_eq!(
            store.load_session(session_id).unwrap().unwrap().token_count,
            0,
            "estimate must clear the stale measured count, never be persisted as one"
        );
    }

    struct EmptyTerminalProvider;

    #[async_trait]
    impl ModelProvider for EmptyTerminalProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for EmptyTerminalProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "EmptyTerminalProvider"
        }
    }

    fn acp_test_agent(workspace_dir: std::path::PathBuf) -> Agent {
        Agent::builder()
            .model_provider(Box::new(EmptyTerminalProvider))
            .tools(
                zeroclaw_runtime::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new()),
            )
            .observer(Arc::from(zeroclaw_runtime::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(
                zeroclaw_runtime::agent::dispatcher::NativeToolDispatcher,
            ))
            .workspace_dir(workspace_dir)
            .exclude_memory(true)
            .build()
            .expect("test agent must build")
    }

    #[test]
    fn acp_terminal_failure_keeps_diagnostic_out_of_localized_delivery() {
        let diagnostic = "provider completed without final text or tool calls";
        let localized = "Réponse terminale invalide.";

        let error = acp_turn_failure_from_parts(diagnostic, Some(localized));

        assert_eq!(error.code, INTERNAL_ERROR);
        assert_eq!(error.message, "Réponse terminale invalide.");
        assert!(
            !error.message.contains(diagnostic),
            "ACP must not expose the stable diagnostic when Fluent supplies delivery text"
        );
    }

    #[tokio::test]
    async fn session_prompt_projects_a_terminal_failure_through_acp_rpc() {
        let cwd = tempfile::tempdir().unwrap();
        let server = Arc::new(AcpServer::new(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
        ));
        let session = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed");
        let session_id = session["sessionId"]
            .as_str()
            .expect("session id")
            .to_string();
        let session = server
            .sessions
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .expect("session must be registered");
        session.session.lock().await.agent = acp_test_agent(cwd.path().to_path_buf());

        let error = server
            .handle_session_prompt(
                &serde_json::json!({"sessionId": session_id, "prompt": "hello"}),
                &serde_json::json!(1),
            )
            .await
            .expect_err("a terminal empty completion must become an ACP error");

        assert_eq!(error.code, INTERNAL_ERROR);
        assert_eq!(
            error.message,
            zeroclaw_runtime::agent::semantic_empty_terminal_completion_message(None)
        );
        assert_ne!(
            error.message, "provider completed without final text or tool calls",
            "ACP wire delivery must not expose the stable diagnostic"
        );
    }

    #[tokio::test]
    async fn process_line_serializes_terminal_failure_without_relogging_localized_text() {
        let cwd = tempfile::tempdir().unwrap();
        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(8);
        let server = Arc::new(AcpServer::new_with_writer(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
        ));
        let session = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed");
        let session_id = session["sessionId"]
            .as_str()
            .expect("session id")
            .to_string();
        let session = server
            .sessions
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .expect("session must be registered");
        session.session.lock().await.agent = acp_test_agent(cwd.path().to_path_buf());

        server
            .process_line(
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 7,
                    "method": "session/prompt",
                    "params": {"sessionId": session_id, "prompt": "hello"}
                })
                .to_string(),
            )
            .await;
        let wire = tokio::time::timeout(Duration::from_secs(5), writer_rx.recv())
            .await
            .expect("serialized ACP response deadline")
            .expect("serialized ACP response");
        let response: Value = serde_json::from_str(&wire).expect("valid JSON-RPC");
        let error = &response["error"];

        assert_eq!(error["code"], INTERNAL_ERROR);
        assert_eq!(
            error["message"],
            zeroclaw_runtime::agent::semantic_empty_terminal_completion_message(None)
        );
        assert_ne!(
            error["message"], "provider completed without final text or tool calls",
            "only the localized delivery projection may reach the ACP wire"
        );

        let error = acp_turn_failure_from_parts(
            "provider completed without final text or tool calls",
            Some("Réponse terminale invalide."),
        );
        assert_eq!(
            error.diagnostic(),
            "provider completed without final text or tool calls"
        );
        assert_eq!(error.message, "Réponse terminale invalide.");
    }

    /// Upper bound for "this must not deadlock" waits in these tests.
    ///
    /// These guards exist to fail a genuine hang, not to assert how fast
    /// `session/new` is. `scripts/ci/parallel_runtime_test_gate.sh` runs the
    /// suite at 16 threads, where the previous 2s budget stopped being a
    /// deadlock guard and became a scheduling assertion: a loaded runner blew
    /// it while the behaviour under test was correct.
    ///
    /// The operations guarded here are sub-second when they are not hung, so
    /// 30s cannot be reached by ordinary contention. It also stays well under
    /// the 60s sleep that `session_new_does_not_wait_for_configured_mcp_servers`
    /// relies on, so that regression is still caught.
    const DEADLOCK_GUARD: Duration = Duration::from_secs(30);

    #[test]
    fn acp_server_config_defaults() {
        let cfg = AcpServerConfig::default();
        assert_eq!(cfg.max_sessions, 10);
        assert_eq!(cfg.session_timeout_secs, 3600);
    }

    #[test]
    fn acp_server_config_deserialize() {
        let json = r#"{"max_sessions": 5, "session_timeout_secs": 1800}"#;
        let cfg: AcpServerConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.max_sessions, 5);
        assert_eq!(cfg.session_timeout_secs, 1800);
    }

    #[test]
    fn acp_server_config_deserialize_partial() {
        let json = r#"{"max_sessions": 3}"#;
        let cfg: AcpServerConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.max_sessions, 3);
        assert_eq!(cfg.session_timeout_secs, 3600);
    }

    #[test]
    fn json_rpc_request_parse() {
        let json = r#"{"jsonrpc":"2.0","method":"initialize","params":{},"id":1}"#;
        let req: JsonRpcRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.method, "initialize");
        assert_eq!(req.id, Some(Value::Number(1.into())));
    }

    #[test]
    fn json_rpc_request_parse_notification() {
        let json = r#"{"jsonrpc":"2.0","method":"session/update","params":{}}"#;
        let req: JsonRpcRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.method, "session/update");
        assert!(req.id.is_none());
    }

    #[test]
    fn json_rpc_response_serialize() {
        let resp = JsonRpcResponse {
            jsonrpc: "2.0",
            result: Some(serde_json::json!({"status": "ok"})),
            error: None,
            id: Value::Number(1.into()),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["jsonrpc"], "2.0");
        assert!(parsed.get("result").is_some());
        assert!(parsed.get("error").is_none());
        assert_eq!(parsed["id"], 1);
    }

    #[tokio::test]
    async fn rpc_request_timeout_drop_removes_pending_responder() {
        let (tx, mut rx) = mpsc::channel::<String>(16);
        let rpc = RpcOutbound::new(tx);

        let result = tokio::time::timeout(
            Duration::from_millis(10),
            rpc.request("session/request_permission", serde_json::json!({})),
        )
        .await;

        assert!(result.is_err());
        assert!(rx.recv().await.is_some());
        assert_eq!(rpc.pending_count(), 0);
    }

    #[test]
    fn initialize_response_uses_acp_v1_shape() {
        let server = AcpServer::new(Config::default(), AcpServerConfig::default());
        let result = server
            .handle_initialize(&serde_json::json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {
                    "name": "test-client",
                    "version": "1.0.0"
                }
            }))
            .unwrap();

        assert_eq!(result["protocolVersion"], 1);
        assert_eq!(result["agentInfo"]["name"], "zeroclaw-acp");
        assert_eq!(result["agentInfo"]["title"], "ZeroClaw ACP");
        assert_eq!(result["agentInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(result["authMethods"], serde_json::json!([]));
        assert_eq!(result["agentCapabilities"]["loadSession"], false);
        assert_eq!(
            result["agentCapabilities"]["promptCapabilities"]["image"],
            false
        );
        assert_eq!(
            result["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
            true
        );
        assert_eq!(
            result["agentCapabilities"]["mcpCapabilities"]["http"],
            false
        );
        assert!(result.get("serverInfo").is_none());
        assert!(result.get("capabilities").is_none());
    }

    #[test]
    fn initialize_caches_client_elicitation_capabilities() {
        let server = AcpServer::new(Config::default(), AcpServerConfig::default());
        let _ = server
            .handle_initialize(&serde_json::json!({
                "protocolVersion": "1.0",
                "clientCapabilities": {
                    "elicitation": { "form": {} }
                }
            }))
            .unwrap();
        let caps = *server.client_elicitation_caps.read().unwrap();
        assert!(caps.form);
        assert!(!caps.url);
    }

    #[test]
    fn initialize_without_elicitation_leaves_default_caps() {
        let server = AcpServer::new(Config::default(), AcpServerConfig::default());
        let _ = server
            .handle_initialize(&serde_json::json!({
                "protocolVersion": "1.0",
                "clientCapabilities": {}
            }))
            .unwrap();
        let caps = *server.client_elicitation_caps.read().unwrap();
        assert!(!caps.form);
        assert!(!caps.url);
    }

    #[test]
    fn initialize_advertises_load_session_when_store_present() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let server = AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            store,
        );
        let result = server.handle_initialize(&serde_json::json!({})).unwrap();
        assert_eq!(result["agentCapabilities"]["loadSession"], true);
        assert_eq!(
            result["agentCapabilities"]["sessionCapabilities"]["resume"],
            serde_json::json!({})
        );
        assert_eq!(
            result["agentCapabilities"]["sessionCapabilities"]["close"],
            serde_json::json!({})
        );
    }

    #[test]
    fn session_new_omits_cwd_when_client_does_not_specify() {
        let config = Config {
            data_dir: PathBuf::from("/not/the/project"),
            ..Default::default()
        };
        let server = AcpServer::new(config, AcpServerConfig::default());

        assert_eq!(server.requested_session_cwd(&serde_json::json!({})), None);
    }

    #[test]
    fn session_new_respects_client_cwd_when_present() {
        let server = AcpServer::new(Config::default(), AcpServerConfig::default());
        let cwd = std::env::current_dir().unwrap();

        assert_eq!(
            server.requested_session_cwd(&serde_json::json!({"cwd": cwd})),
            Some(cwd),
        );
    }

    #[tokio::test]
    async fn session_new_ignores_cwd_when_equal_to_install_root() {
        // When a client passes cwd = '.' (resolved to the install root), the
        // session must still use the per-agent workspace — not the daemon cwd.
        let cwd = tempfile::tempdir().unwrap();
        // A fully-wired config (valid `anthropic.default` provider + `test-agent`)
        // so agent construction succeeds. A failing construction would emit the
        // shared "ACP session/new failed" log line and race the attribution test
        // that matches events by message text alone.
        let mut config = make_test_config(cwd.path());
        // Pin the install root to the temp dir (parent of config_path) so
        // install_root_dir() resolves to a real, canonicalizable directory.
        config.config_path = cwd.path().join("config.toml");
        let server = AcpServer::new(config, AcpServerConfig::default());
        let snapshot = server.config_snapshot();
        let install_root = snapshot.install_root_dir();
        let expected_workspace = snapshot.agent_workspace_dir("test-agent");

        // Pass install_root as cwd — simulates what Thunderbolt does with cwd: '.'
        let result = server
            .handle_session_new(&serde_json::json!({
                "cwd": install_root.to_string_lossy(),
                "agentAlias": "test-agent",
            }))
            .await
            .expect("session/new must succeed");

        let session_workspace = result["workspaceDir"].as_str().unwrap();

        // Positive contract: workspaceDir is exactly the per-agent workspace.
        // Asserting the concrete value (not merely "!= install_root") is what
        // makes this a real regression test — the per-agent workspace is a
        // subdirectory of the install root, so an inequality check passes even
        // when the guard is removed and cannot detect the regression.
        assert_eq!(
            session_workspace,
            expected_workspace.to_string_lossy(),
            "cwd equal to install_root must resolve to the per-agent workspace"
        );
    }

    #[tokio::test]
    async fn session_new_pins_explicit_subdir_under_install_root() {
        // A client that explicitly narrows the session to a subdirectory under
        // the install root must have that exact directory honored as the
        // file-access boundary. Only a cwd equal to the install root itself is
        // treated as the '.' placeholder; anything narrower must NOT be widened
        // back to the whole per-agent workspace.
        let cwd = tempfile::tempdir().unwrap();
        let mut config = make_test_config(cwd.path());
        config.config_path = cwd.path().join("config.toml");
        let server = AcpServer::new(config, AcpServerConfig::default());
        let snapshot = server.config_snapshot();
        let install_root = snapshot.install_root_dir();
        let agent_workspace = snapshot.agent_workspace_dir("test-agent");

        // A real, canonicalizable subdirectory under the install root that is
        // NOT the per-agent workspace, so the two outcomes are distinguishable.
        let explicit_subdir = install_root.join("project-subdir");
        std::fs::create_dir_all(&explicit_subdir).unwrap();
        let expected = std::fs::canonicalize(&explicit_subdir).unwrap();
        assert_ne!(
            expected,
            std::fs::canonicalize(&agent_workspace).unwrap_or(agent_workspace),
            "test setup: the explicit subdir must differ from the agent workspace"
        );

        let result = server
            .handle_session_new(&serde_json::json!({
                "cwd": explicit_subdir.to_string_lossy(),
                "agentAlias": "test-agent",
            }))
            .await
            .expect("session/new must succeed");

        let session_workspace = result["workspaceDir"].as_str().unwrap();
        assert_eq!(
            session_workspace,
            expected.to_string_lossy(),
            "an explicit subdirectory under the install root must be honored \
             exactly, not widened to the per-agent workspace"
        );
    }

    /// Front-door proof for the CLI stdio surface. The tests above call
    /// `handle_session_new` directly; this one drives the real stdio serve loop
    /// (`serve_reader`, the exact framing loop `run()` uses for `zeroclaw acp`)
    /// through an in-memory pipe, feeding newline-delimited JSON-RPC just as an
    /// editor/IDE ACP client would over the process's stdin. An omitted-`cwd`
    /// `session/new` must return the per-agent workspace — the behavior this PR
    /// introduces — not the daemon process CWD.
    #[tokio::test]
    async fn stdio_front_door_omitted_cwd_uses_agent_workspace() {
        use tokio::io::AsyncWriteExt;

        let cwd = tempfile::tempdir().unwrap();
        let mut config = make_test_config(cwd.path());
        // Pin config_path so `agent_workspace_dir` resolves under a real,
        // canonicalizable install root.
        config.config_path = cwd.path().join("config.toml");
        let expected_ws = config
            .agent_workspace_dir("test-agent")
            .to_string_lossy()
            .into_owned();

        // The server writes response frames to `writer_rx`; no store, so
        // `session/new` skips persistence.
        let (writer_tx, mut writer_rx) = mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer(
            config,
            AcpServerConfig::default(),
            writer_tx,
        ));

        // In-memory stdin: the server reads `server_stdin`; the test writes
        // framed JSON-RPC to `client`.
        let (mut client, server_stdin) = tokio::io::duplex(4096);
        let reader = Arc::clone(&server);
        let reader_task =
            zeroclaw_spawn::spawn!(async move { reader.serve_reader(server_stdin).await });

        client
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
            .await
            .unwrap();
        client
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\
                  \"params\":{\"agentAlias\":\"test-agent\"}}\n",
            )
            .await
            .unwrap();
        client.flush().await.unwrap();

        let workspace_dir = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(frame) = writer_rx.recv().await {
                let value: Value = match serde_json::from_str(&frame) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if value.get("id").and_then(|i| i.as_i64()) == Some(2) {
                    if let Some(err) = value.get("error") {
                        panic!("session/new returned an error: {err}");
                    }
                    return value["result"]["workspaceDir"].as_str().map(String::from);
                }
            }
            None
        })
        .await
        .expect("session/new response should arrive before timeout");

        drop(client); // EOF → serve_reader returns
        let _ = reader_task.await;

        assert_eq!(
            workspace_dir.as_deref(),
            Some(expected_ws.as_str()),
            "omitted-cwd session/new over the real stdio serve loop must return \
             the per-agent workspace, not the daemon CWD"
        );
    }

    #[tokio::test]
    async fn session_new_does_not_wait_for_configured_mcp_servers() {
        let cwd = tempfile::tempdir().unwrap();
        // The configured server touches this before sleeping, so its absence
        // is direct evidence the child was never launched. Without it the test
        // can only infer "did not wait" from elapsed time, which says nothing
        // about a server that is spawned but not awaited.
        let spawn_marker = cwd.path().join("mcp-server-was-spawned");
        let mut config = Config {
            data_dir: cwd.path().to_path_buf(),
            providers: {
                let mut p = zeroclaw_config::providers::Providers::default();
                p.models.openrouter.insert(
                    "default".to_string(),
                    zeroclaw_config::schema::OpenRouterModelProviderConfig {
                        base: zeroclaw_config::schema::ModelProviderConfig {
                            model: Some("test-model".to_string()),
                            ..Default::default()
                        },
                        management_api_key: None,
                        credit_balance_enabled: false,
                    },
                );
                p
            },
            mcp: zeroclaw_config::schema::McpConfig {
                enabled: true,
                servers: vec![zeroclaw_config::schema::McpServerConfig {
                    name: "slow".to_string(),
                    transport: zeroclaw_config::schema::McpTransport::Stdio,
                    command: "/bin/sh".to_string(),
                    args: vec![
                        "-c".to_string(),
                        format!("touch {}; sleep 60", spawn_marker.display()),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        config.risk_profiles.insert(
            "default".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        config.runtime_profiles.insert(
            "default".to_string(),
            zeroclaw_config::schema::RuntimeProfileConfig::default(),
        );
        // Grant the slow server to the agent. Without a bundle grant,
        // `mcp_servers_for_agent` returns nothing and the assertions below hold
        // no matter what `session/new` does, which would make this test
        // vacuous. With the grant, flipping `acp_enable_mcp` on is enough to
        // spawn the child and block on its 60s sleep.
        config.mcp_bundles.insert(
            "slow-bundle".to_string(),
            zeroclaw_config::schema::McpBundleConfig {
                servers: vec!["slow".to_string()],
                exclude: Vec::new(),
            },
        );
        let mut agent = dispatchable_test_agent("openrouter.default");
        agent.mcp_bundles = vec!["slow-bundle".to_string()];
        config.agents.insert("test-agent".to_string(), agent);
        let server = AcpServer::new(config, AcpServerConfig::default());

        let result = tokio::time::timeout(
            DEADLOCK_GUARD,
            server.handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent",
                "mcpServers": []
            })),
        )
        .await
        .expect("session/new must not hang on configured MCP startup")
        .expect("session/new should create a session");

        assert!(result["sessionId"].as_str().is_some());
        assert!(
            !spawn_marker.exists(),
            "session/new must not launch configured MCP servers (acp_enable_mcp is off)"
        );
    }

    #[tokio::test]
    async fn session_new_agent_init_failure_log_is_attributed_and_redacted() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        const EXPOSED_PREFIX: &str = "sk-ant-z";
        let cwd = tempfile::tempdir().unwrap();
        let mut config = Config {
            data_dir: cwd.path().to_path_buf(),
            providers: {
                let mut providers = zeroclaw_config::providers::Providers::default();
                providers.models.openrouter.insert(
                    "default".to_string(),
                    zeroclaw_config::schema::OpenRouterModelProviderConfig {
                        base: zeroclaw_config::schema::ModelProviderConfig {
                            api_key: Some("sk-ant-zeroclaw_test_credential".to_string()),
                            model: Some("test-model".to_string()),
                            ..Default::default()
                        },
                        management_api_key: None,
                        credit_balance_enabled: false,
                    },
                );
                providers
            },
            ..Default::default()
        };
        config.risk_profiles.insert(
            "default".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        config.agents.insert(
            "test-agent".to_string(),
            dispatchable_test_agent("openrouter.default"),
        );
        let server = AcpServer::new(config, AcpServerConfig::default());

        let error = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent",
            }))
            .await
            .expect_err("the mismatched credential must fail agent construction");
        assert!(
            error.message.contains("API key prefix mismatch"),
            "the RPC error must retain the agent construction failure: {}",
            error.message
        );
        assert!(error.message.contains("[REDACTED]"));
        assert!(
            !error.message.contains(EXPOSED_PREFIX),
            "the RPC error must not expose the credential fragment: {}",
            error.message
        );

        let deadline = std::time::Instant::now() + DEADLOCK_GUARD;
        let event = loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "agent init failure event was not emitted"
            );
            match tokio::time::timeout(remaining.min(Duration::from_millis(50)), rx.recv()).await {
                Ok(Ok(value))
                    if value.get("message").and_then(Value::as_str)
                        == Some("ACP session/new failed: agent init error") =>
                {
                    break value;
                }
                Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    panic!("log broadcast closed before the agent init failure event")
                }
                Err(_elapsed) => {}
            }
        };

        assert_eq!(event["severity_text"], "ERROR");
        assert_eq!(event["event"]["category"], "channel");
        assert_eq!(event["event"]["action"], "fail");
        assert_eq!(event["event"]["outcome"], "failure");
        assert_eq!(event["zeroclaw"]["channel_type"], "acp");
        assert_eq!(event["zeroclaw"]["agent_alias"], "test-agent");
        assert_eq!(event["zeroclaw"]["model_provider"], "openrouter.default");
        assert_eq!(event["zeroclaw"]["model"], "test-model");
        assert!(
            event["zeroclaw"]["session_key"]
                .as_str()
                .is_some_and(|value| !value.is_empty()),
            "the generated session key must be harvested as attribution: {event}"
        );
        assert_eq!(
            event["attributes"]["workspace_dir"],
            std::fs::canonicalize(cwd.path())
                .unwrap()
                .to_string_lossy()
                .as_ref()
        );
        let logged_error = event["attributes"]["error"]
            .as_str()
            .expect("the failure event must retain sanitized error detail");
        assert!(logged_error.contains("API key prefix mismatch"));
        assert!(logged_error.contains("openrouter"));
        assert!(logged_error.contains("[REDACTED]"));
        assert!(
            !logged_error.contains(EXPOSED_PREFIX),
            "the persisted event must not contain the credential fragment: {logged_error}"
        );
    }

    /// Spin up a wiremock server speaking the minimum MCP HTTP handshake
    /// (`initialize` → `notifications/initialized` → `tools/list`) advertising a
    /// single tool. HTTP transport keeps the test cross-platform (no stdio
    /// scripts). Mirrors the runtime crate'shelper.
    async fn start_mock_mcp_http_server(tool_name: &str) -> wiremock::MockServer {
        use wiremock::matchers::{body_partial_json, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "initialize"}),
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Mcp-Session-Id", "sess-1")
                    .set_body_json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "remote", "version": "0.1.0"}
                        }
                    })),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "notifications/initialized"}),
            ))
            .respond_with(ResponseTemplate::new(202))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "tools/list"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {"tools": [{
                    "name": tool_name,
                    "description": "List finance records",
                    "inputSchema": {"type": "object"}
                }]}
            })))
            .mount(&server)
            .await;
        server
    }

    /// `make_test_config` plus an MCP server (`remote`, HTTP transport at
    /// `mock_uri`) granted to `test-agent` through the `b1` mcp_bundle.
    fn make_mcp_granting_test_config(cwd: &std::path::Path, mock_uri: String) -> Config {
        use zeroclaw_config::schema::{McpBundleConfig, McpServerConfig, McpTransport};

        let mut cfg = make_test_config(cwd);
        cfg.mcp.enabled = true;
        cfg.mcp.deferred_loading = false;
        cfg.mcp.servers = vec![McpServerConfig {
            name: "remote".into(),
            transport: McpTransport::Http,
            url: Some(mock_uri),
            ..Default::default()
        }];
        cfg.mcp_bundles.insert(
            "b1".into(),
            McpBundleConfig {
                servers: vec!["remote".into()],
                exclude: vec![],
            },
        );
        cfg.agents
            .get_mut("test-agent")
            .expect("test-agent must exist")
            .mcp_bundles = vec!["b1".into()];
        cfg
    }

    #[test]
    fn agent_acp_enable_mcp_defaults_off() {
        assert!(
            !zeroclaw_config::schema::AliasedAgentConfig::default().acp_enable_mcp,
            "MCP must stay opt-in per agent so session/new is prompt by default (#8193)"
        );
    }

    #[tokio::test]
    async fn session_new_skips_mcp_by_default() {
        let cwd = tempfile::tempdir().unwrap();
        let server = start_mock_mcp_http_server("records.list").await;
        let config = make_mcp_granting_test_config(cwd.path(), server.uri());
        let acp = AcpServer::new(config, AcpServerConfig::default());

        acp.handle_session_new(&serde_json::json!({
            "cwd": cwd.path().to_string_lossy(),
            "agentAlias": "test-agent"
        }))
        .await
        .expect("session/new must succeed");

        let requests = server
            .received_requests()
            .await
            .expect("mock records requests");
        assert!(
            requests.is_empty(),
            "default ACP session must not connect to granted MCP servers; got {} request(s)",
            requests.len()
        );
    }

    #[tokio::test]
    async fn session_new_loads_mcp_bundles_when_agent_opts_in() {
        let cwd = tempfile::tempdir().unwrap();
        let server = start_mock_mcp_http_server("records.list").await;
        let mut config = make_mcp_granting_test_config(cwd.path(), server.uri());
        config
            .agents
            .get_mut("test-agent")
            .expect("test-agent must exist")
            .acp_enable_mcp = true;
        let acp = AcpServer::new(config, AcpServerConfig::default());

        acp.handle_session_new(&serde_json::json!({
            "cwd": cwd.path().to_string_lossy(),
            "agentAlias": "test-agent"
        }))
        .await
        .expect("session/new must succeed");

        let requests = server
            .received_requests()
            .await
            .expect("mock records requests");
        assert!(
            requests.iter().any(|r| {
                std::str::from_utf8(&r.body)
                    .map(|b| b.contains("tools/list"))
                    .unwrap_or(false)
            }),
            "agent with acp_enable_mcp must list tools from granted MCP servers; \
             got {} request(s)",
            requests.len()
        );
    }

    #[tokio::test]
    async fn session_new_auto_selects_sole_configured_agent_when_alias_omitted() {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = Config {
            data_dir: cwd.path().to_path_buf(),
            providers: {
                let mut p = zeroclaw_config::providers::Providers::default();
                p.models.openrouter.insert(
                    "default".to_string(),
                    zeroclaw_config::schema::OpenRouterModelProviderConfig {
                        base: zeroclaw_config::schema::ModelProviderConfig {
                            api_key: Some("test-key".to_string()),
                            model: Some("test-model".to_string()),
                            ..Default::default()
                        },
                        management_api_key: None,
                        credit_balance_enabled: false,
                    },
                );
                p
            },
            ..Default::default()
        };
        config.risk_profiles.insert(
            "default".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        config.runtime_profiles.insert(
            "default".to_string(),
            zeroclaw_config::schema::RuntimeProfileConfig::default(),
        );
        config.agents.insert(
            "only-agent".to_string(),
            dispatchable_test_agent("openrouter.default"),
        );
        let server = AcpServer::new(config, AcpServerConfig::default());

        let result = tokio::time::timeout(
            DEADLOCK_GUARD,
            server.handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "mcpServers": []
            })),
        )
        .await
        .expect("session/new should not block")
        .expect("session/new should auto-select the sole configured agent");

        assert!(result["sessionId"].as_str().is_some());
    }

    #[tokio::test]
    async fn session_new_requires_alias_when_multiple_agents_configured() {
        let mut config = Config::default();
        config.agents.insert(
            "agent-one".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig::default(),
        );
        config.agents.insert(
            "agent-two".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig::default(),
        );
        let server = AcpServer::new(config, AcpServerConfig::default());

        let err = server
            .handle_session_new(&serde_json::json!({"mcpServers": []}))
            .await
            .expect_err("session/new without agentAlias should fail when multiple agents exist");

        assert_eq!(err.code, INVALID_PARAMS);
        assert!(
            err.message.contains("agentAlias"),
            "error should mention agentAlias, got: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn session_new_uses_config_default_agent_when_alias_omitted_and_multiple_agents() {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = Config {
            data_dir: cwd.path().to_path_buf(),
            providers: {
                let mut p = zeroclaw_config::providers::Providers::default();
                p.models.openrouter.insert(
                    "default".to_string(),
                    zeroclaw_config::schema::OpenRouterModelProviderConfig {
                        base: zeroclaw_config::schema::ModelProviderConfig {
                            api_key: Some("test-key".to_string()),
                            model: Some("test-model".to_string()),
                            ..Default::default()
                        },
                        management_api_key: None,
                        credit_balance_enabled: false,
                    },
                );
                p
            },
            ..Default::default()
        };
        config.risk_profiles.insert(
            "default".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        config.runtime_profiles.insert(
            "default".to_string(),
            zeroclaw_config::schema::RuntimeProfileConfig::default(),
        );
        config.agents.insert(
            "agent-alpha".to_string(),
            dispatchable_test_agent("openrouter.default"),
        );
        config.agents.insert(
            "agent-beta".to_string(),
            dispatchable_test_agent("openrouter.default"),
        );
        config.acp.default_agent = Some("agent-alpha".to_string());
        let server = AcpServer::new(config, AcpServerConfig::default());

        let result = tokio::time::timeout(
            DEADLOCK_GUARD,
            server.handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "mcpServers": []
            })),
        )
        .await
        .expect("should not block")
        .expect("should select agent-alpha from config.acp.default_agent");

        assert!(result["sessionId"].as_str().is_some());
    }

    #[tokio::test]
    async fn session_new_explicit_alias_overrides_config_default_agent() {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = Config {
            data_dir: cwd.path().to_path_buf(),
            providers: {
                let mut p = zeroclaw_config::providers::Providers::default();
                p.models.openrouter.insert(
                    "default".to_string(),
                    zeroclaw_config::schema::OpenRouterModelProviderConfig {
                        base: zeroclaw_config::schema::ModelProviderConfig {
                            api_key: Some("test-key".to_string()),
                            model: Some("test-model".to_string()),
                            ..Default::default()
                        },
                        management_api_key: None,
                        credit_balance_enabled: false,
                    },
                );
                p
            },
            ..Default::default()
        };
        config.risk_profiles.insert(
            "default".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        config.runtime_profiles.insert(
            "default".to_string(),
            zeroclaw_config::schema::RuntimeProfileConfig::default(),
        );
        config.agents.insert(
            "agent-alpha".to_string(),
            dispatchable_test_agent("openrouter.default"),
        );
        config.agents.insert(
            "agent-beta".to_string(),
            dispatchable_test_agent("openrouter.default"),
        );
        config.acp.default_agent = Some("agent-alpha".to_string());
        let server = AcpServer::new(config, AcpServerConfig::default());

        // Explicit alias should win over config default
        let result = tokio::time::timeout(
            DEADLOCK_GUARD,
            server.handle_session_new(&serde_json::json!({
                "agentAlias": "agent-beta",
                "cwd": cwd.path().to_string_lossy(),
                "mcpServers": []
            })),
        )
        .await
        .expect("should not block")
        .expect("should use agent-beta despite default_agent = agent-alpha");

        assert!(result["sessionId"].as_str().is_some());
    }

    /// `make_test_config` plus `agent-alpha`/`agent-beta`, for exercising the
    /// connection-default slot of the `session/new` alias precedence chain.
    fn dispatchable_test_agent(
        model_provider: &str,
    ) -> zeroclaw_config::schema::AliasedAgentConfig {
        zeroclaw_config::schema::AliasedAgentConfig {
            model_provider: model_provider.into(),
            risk_profile: "default".into(),
            runtime_profile: "default".into(),
            ..Default::default()
        }
    }

    fn two_agent_config(cwd: &std::path::Path) -> Config {
        let mut cfg = make_test_config(cwd);
        for alias in ["agent-alpha", "agent-beta"] {
            cfg.agents.insert(
                alias.to_string(),
                dispatchable_test_agent("anthropic.default"),
            );
        }
        cfg
    }

    async fn session_agent_alias(server: &AcpServer, session_id: &str) -> String {
        let sessions = server.sessions.lock().await;
        sessions
            .get(session_id)
            .expect("session must exist")
            .agent_alias
            .to_string()
    }

    #[tokio::test]
    async fn session_new_uses_connection_default_agent_when_alias_omitted() {
        let cwd = tempfile::tempdir().unwrap();
        let server = AcpServer::new(two_agent_config(cwd.path()), AcpServerConfig::default())
            .with_connection_default_agent(Some("agent-beta".to_string()));

        let result = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "mcpServers": []
            }))
            .await
            .expect("session/new should use the connection default agent");

        let session_id = result["sessionId"].as_str().unwrap();
        assert_eq!(session_agent_alias(&server, session_id).await, "agent-beta");
    }

    #[tokio::test]
    async fn session_new_explicit_alias_overrides_connection_default_agent() {
        let cwd = tempfile::tempdir().unwrap();
        let server = AcpServer::new(two_agent_config(cwd.path()), AcpServerConfig::default())
            .with_connection_default_agent(Some("agent-beta".to_string()));

        let result = server
            .handle_session_new(&serde_json::json!({
                "agentAlias": "agent-alpha",
                "cwd": cwd.path().to_string_lossy(),
                "mcpServers": []
            }))
            .await
            .expect("explicit agentAlias should win over the connection default");

        let session_id = result["sessionId"].as_str().unwrap();
        assert_eq!(
            session_agent_alias(&server, session_id).await,
            "agent-alpha"
        );
    }

    #[tokio::test]
    async fn session_new_connection_default_agent_overrides_config_default_agent() {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = two_agent_config(cwd.path());
        config.acp.default_agent = Some("agent-alpha".to_string());
        let server = AcpServer::new(config, AcpServerConfig::default())
            .with_connection_default_agent(Some("agent-beta".to_string()));

        let result = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "mcpServers": []
            }))
            .await
            .expect("connection default should win over [acp].default_agent");

        let session_id = result["sessionId"].as_str().unwrap();
        assert_eq!(session_agent_alias(&server, session_id).await, "agent-beta");
    }

    #[tokio::test]
    async fn session_new_unknown_connection_default_agent_errors_like_explicit_alias() {
        let cwd = tempfile::tempdir().unwrap();
        let server = AcpServer::new(two_agent_config(cwd.path()), AcpServerConfig::default())
            .with_connection_default_agent(Some("ghost".to_string()));

        let err = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "mcpServers": []
            }))
            .await
            .expect_err("an unconfigured connection default must fail session/new");

        assert_eq!(err.code, INVALID_PARAMS);
        assert!(
            err.message.contains("Unknown agent"),
            "error should reuse the explicit-alias validation message, got: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn session_new_blank_connection_default_agent_is_treated_as_absent() {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = two_agent_config(cwd.path());
        config.acp.default_agent = Some("agent-alpha".to_string());
        let server = AcpServer::new(config, AcpServerConfig::default())
            .with_connection_default_agent(Some("  ".to_string()));

        let result = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "mcpServers": []
            }))
            .await
            .expect("blank connection default should fall through to config default");

        let session_id = result["sessionId"].as_str().unwrap();
        assert_eq!(
            session_agent_alias(&server, session_id).await,
            "agent-alpha"
        );
    }

    #[tokio::test]
    async fn session_load_restore_ignores_connection_default_when_persisted_agent_deleted() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());

        let session_id = "sess-restore-ignores-conn-default";
        store
            .create_session(
                session_id,
                "ghost-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();

        let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let mut config = two_agent_config(cwd.path());
        config.acp.default_agent = Some("agent-alpha".to_string());
        let server = AcpServer::new_with_writer_and_store(
            config,
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        )
        .with_connection_default_agent(Some("agent-beta".to_string()));

        server
            .handle_session_load(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/load must succeed for a deleted persisted agent");

        // Operator `[acp].default_agent` wins; `?agent=` must not rebind restore.
        assert_eq!(
            session_agent_alias(&server, session_id).await,
            "agent-alpha"
        );
    }

    #[tokio::test]
    async fn session_new_disabled_connection_default_agent_errors_like_explicit_alias() {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = two_agent_config(cwd.path());
        config.agents.get_mut("agent-beta").unwrap().enabled = false;
        let server = AcpServer::new(config, AcpServerConfig::default())
            .with_connection_default_agent(Some("agent-beta".to_string()));

        let err = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "mcpServers": []
            }))
            .await
            .expect_err("a disabled connection default must fail session/new");

        assert_eq!(err.code, INVALID_PARAMS);
        assert!(
            err.message.contains("not enabled for dispatch"),
            "expected disabled-agent error, got: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn session_new_disabled_explicit_alias_errors() {
        let cwd = tempfile::tempdir().unwrap();
        let mut config = two_agent_config(cwd.path());
        config.agents.get_mut("agent-beta").unwrap().enabled = false;
        let server = AcpServer::new(config, AcpServerConfig::default());

        let err = server
            .handle_session_new(&serde_json::json!({
                "agentAlias": "agent-beta",
                "cwd": cwd.path().to_string_lossy(),
                "mcpServers": []
            }))
            .await
            .expect_err("explicit disabled alias must fail session/new");

        assert_eq!(err.code, INVALID_PARAMS);
        assert!(err.message.contains("not enabled for dispatch"));
    }

    #[tokio::test]
    async fn session_load_restore_skips_missing_config_default_to_sole_agent() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());

        let session_id = "sess-restore-missing-config-default";
        store
            .create_session(
                session_id,
                "ghost-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();

        let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let mut config = make_test_config(cwd.path());
        config.agents.clear();
        config.agents.insert(
            "agent-beta".to_string(),
            dispatchable_test_agent("anthropic.default"),
        );
        // Missing config default is skipped; sole configured agent applies.
        // Connection default stays out of the restore chain.
        config.acp.default_agent = Some("agent-alpha".to_string());
        let server = AcpServer::new_with_writer_and_store(
            config,
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        )
        .with_connection_default_agent(Some("ghost".to_string()));

        server
            .handle_session_load(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/load must skip a missing config default");

        assert_eq!(session_agent_alias(&server, session_id).await, "agent-beta");
    }

    #[tokio::test]
    async fn session_resume_restore_skips_disabled_persisted_owner() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());

        let session_id = "sess-resume-disabled-owner";
        store
            .create_session(
                session_id,
                "agent-alpha",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();

        let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let mut config = two_agent_config(cwd.path());
        config.agents.insert(
            "agent-gamma".to_string(),
            dispatchable_test_agent("anthropic.default"),
        );
        config.agents.get_mut("agent-alpha").unwrap().enabled = false;
        config.acp.default_agent = Some("agent-beta".to_string());
        let server = AcpServer::new_with_writer_and_store(
            config,
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        )
        // Tempting transport rebind — must lose to operator default.
        .with_connection_default_agent(Some("agent-gamma".to_string()));

        server
            .handle_session_resume(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/resume must skip a disabled persisted owner");

        assert_eq!(session_agent_alias(&server, session_id).await, "agent-beta");
    }

    #[tokio::test]
    async fn session_resume_restore_ignores_connection_default_when_persisted_agent_deleted() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());

        let session_id = "sess-resume-ignores-conn-default";
        store
            .create_session(
                session_id,
                "ghost-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();

        let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let mut config = two_agent_config(cwd.path());
        config.acp.default_agent = Some("agent-alpha".to_string());
        let server = AcpServer::new_with_writer_and_store(
            config,
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        )
        .with_connection_default_agent(Some("agent-beta".to_string()));

        server
            .handle_session_resume(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/resume must succeed for a deleted persisted agent");

        assert_eq!(
            session_agent_alias(&server, session_id).await,
            "agent-alpha"
        );
    }

    #[test]
    fn json_rpc_error_response_serialize() {
        let resp = JsonRpcResponse {
            jsonrpc: "2.0",
            result: None,
            error: Some(JsonRpcError {
                code: METHOD_NOT_FOUND,
                message: "Method not found".to_string(),
                data: None,
            }),
            id: Value::Number(1.into()),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert!(parsed.get("error").is_some());
        assert_eq!(parsed["error"]["code"], -32601);
        assert!(parsed.get("result").is_none());
    }

    #[test]
    fn json_rpc_notification_serialize() {
        let notif = JsonRpcNotification {
            jsonrpc: "2.0",
            method: "session/update",
            params: serde_json::json!({
                "sessionId": "test-sid",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "hello" }
                }
            }),
        };
        let json = serde_json::to_string(&notif).unwrap();
        assert!(json.contains(r#""method":"session/update""#));
        assert!(json.contains(r#""sessionUpdate":"agent_message_chunk""#));
        assert!(json.contains(r#""text":"hello""#));
    }

    #[tokio::test]
    async fn acp_smoke_transcript_initialize_inbound_blob_outbound_delivery() {
        struct ScriptedDeliverFileProvider {
            requests: Arc<parking_lot::Mutex<Vec<Vec<ChatMessage>>>>,
            calls: std::sync::atomic::AtomicUsize,
            forbidden_blobs: [String; 2],
        }

        impl zeroclaw_api::attribution::Attributable for ScriptedDeliverFileProvider {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Provider(
                    zeroclaw_api::attribution::ProviderKind::Model(
                        zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }

            fn alias(&self) -> &str {
                "ScriptedDeliverFileProvider"
            }
        }

        #[async_trait]
        impl ModelProvider for ScriptedDeliverFileProvider {
            fn capabilities(&self) -> zeroclaw_api::model_provider::ProviderCapabilities {
                zeroclaw_api::model_provider::ProviderCapabilities {
                    native_tool_calling: true,
                    ..Default::default()
                }
            }

            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("the ACP smoke must use structured native tool calling")
            }

            async fn chat(
                &self,
                request: zeroclaw_api::model_provider::ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<zeroclaw_api::model_provider::ChatResponse> {
                self.requests.lock().push(request.messages.to_vec());
                match self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => {
                        let deliver_file = request
                            .tools
                            .and_then(|tools| tools.iter().find(|tool| tool.name == "deliver_file"))
                            .ok_or_else(|| anyhow::Error::msg("deliver_file was not offered"))?;
                        anyhow::ensure!(
                            deliver_file.parameters["required"].as_array().is_some_and(
                                |required| required.iter().any(|value| value == "path")
                            ),
                            "deliver_file path requirement was not exposed"
                        );
                        Ok(zeroclaw_api::model_provider::ChatResponse {
                            text: None,
                            tool_calls: vec![ToolCall {
                                id: "tc-deliver".to_string(),
                                name: "deliver_file".to_string(),
                                arguments: serde_json::json!({
                                    "path": "out.pdf",
                                    "mimeType": "application/pdf"
                                })
                                .to_string(),
                                extra_content: None,
                            }],
                            usage: None,
                            reasoning_content: None,
                        })
                    }
                    1 => {
                        let correlated_result = request.messages.iter().find(|message| {
                            if message.role != "tool" {
                                return false;
                            }
                            let Ok(value) = serde_json::from_str::<Value>(&message.content) else {
                                return false;
                            };
                            value["tool_call_id"] == "tc-deliver"
                                && value["content"].as_str().is_some_and(|content| {
                                    content.contains("Delivered out.pdf")
                                        && content.contains("attachment://deliver/")
                                })
                        });
                        anyhow::ensure!(
                            correlated_result.is_some(),
                            "the correlated deliver_file result was not returned to the provider"
                        );
                        anyhow::ensure!(
                            request.messages.iter().all(|message| self
                                .forbidden_blobs
                                .iter()
                                .all(|blob| !message.content.contains(blob))),
                            "base64 leaked into the provider-visible tool round"
                        );
                        Ok(zeroclaw_api::model_provider::ChatResponse {
                            text: Some("Delivered the requested file.".to_string()),
                            tool_calls: Vec::new(),
                            usage: None,
                            reasoning_content: None,
                        })
                    }
                    _ => anyhow::bail!("unexpected extra provider request"),
                }
            }
        }

        async fn response_for_id(
            writer_rx: &mut tokio::sync::mpsc::Receiver<String>,
            id: i64,
        ) -> Value {
            tokio::time::timeout(DEADLOCK_GUARD, async {
                loop {
                    let wire = writer_rx.recv().await.expect("ACP writer must remain open");
                    let value: Value = serde_json::from_str(&wire).expect("valid JSON-RPC frame");
                    if value.get("id").and_then(Value::as_i64) == Some(id) {
                        return value;
                    }
                }
            })
            .await
            .expect("ACP response deadline")
        }

        let workspace = tempfile::tempdir().unwrap();
        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(32);
        let mut config = make_test_config(workspace.path());
        // This transcript exercises selected delivery on the minimal ACP catalog plus deliver_file.
        config.tools.optional = vec!["deliver_file".into()];
        config
            .risk_profiles
            .get_mut("default")
            .expect("default risk profile")
            .auto_approve
            .push("deliver_file".to_string());
        let server = Arc::new(AcpServer::new_with_writer(
            config,
            AcpServerConfig::default(),
            writer_tx,
        ));

        server
            .process_line(
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": 1,
                        "clientCapabilities": {},
                        "clientInfo": { "name": "smoke-client", "version": "1.0.0" }
                    }
                })
                .to_string(),
            )
            .await;
        let init = response_for_id(&mut writer_rx, 1).await;
        assert_eq!(init["result"]["protocolVersion"], 1);
        assert_eq!(
            init["result"]["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
            true
        );

        server
            .process_line(
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "session/new",
                    "params": {
                        "cwd": workspace.path().to_string_lossy(),
                        "agentAlias": "test-agent"
                    }
                })
                .to_string(),
            )
            .await;
        let new_session = response_for_id(&mut writer_rx, 2).await;
        let session_id = new_session["result"]["sessionId"]
            .as_str()
            .expect("session/new response must contain a session id")
            .to_string();

        let outbound = b"%PDF-outbound-doc";
        let outbound_b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, outbound);
        let inbound = b"%PDF-inbound-doc";
        let inbound_b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, inbound);
        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let session = server
            .sessions
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .expect("session/new must register the session");
        {
            let mut session = session.session.lock().await;
            session
                .agent
                .set_model_provider(Box::new(ScriptedDeliverFileProvider {
                    requests: Arc::clone(&requests),
                    calls: std::sync::atomic::AtomicUsize::new(0),
                    forbidden_blobs: [inbound_b64.clone(), outbound_b64.clone()],
                }));
        }

        std::fs::write(workspace.path().join("out.pdf"), outbound).unwrap();
        assert!(
            !workspace.path().join("uploads").exists(),
            "the smoke must not preload the inbound resource"
        );

        server
            .process_line(
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "session/prompt",
                    "params": {
                        "sessionId": session_id,
                        "prompt": [{
                            "type": "resource",
                            "resource": {
                                "uri": "file:///docs/in.pdf",
                                "mimeType": "application/pdf",
                                "blob": inbound_b64
                            }
                        }]
                    }
                })
                .to_string(),
            )
            .await;

        let frames = tokio::time::timeout(DEADLOCK_GUARD, async {
            let mut frames = Vec::new();
            loop {
                let wire = writer_rx.recv().await.expect("ACP writer must remain open");
                let value: Value = serde_json::from_str(&wire).expect("valid JSON-RPC frame");
                let is_prompt_response = value.get("id").and_then(Value::as_i64) == Some(3);
                frames.push(value);
                if is_prompt_response {
                    return frames;
                }
            }
        })
        .await
        .expect("session/prompt response deadline");

        let prompt_response = frames
            .iter()
            .find(|frame| frame.get("id").and_then(Value::as_i64) == Some(3))
            .expect("session/prompt response");
        assert_eq!(prompt_response["result"]["stopReason"], "end_turn");
        assert_eq!(
            prompt_response["result"]["content"],
            "Delivered the requested file."
        );

        let tool_call = frames
            .iter()
            .find(|frame| {
                frame
                    .pointer("/params/update/sessionUpdate")
                    .and_then(Value::as_str)
                    == Some("tool_call")
            })
            .expect("wire-visible tool_call notification");
        let tool_update = frames
            .iter()
            .find(|frame| {
                frame
                    .pointer("/params/update/sessionUpdate")
                    .and_then(Value::as_str)
                    == Some("tool_call_update")
            })
            .expect("wire-visible tool_call_update notification");
        assert_eq!(tool_call["params"]["update"]["toolCallId"], "tc-deliver");
        assert_eq!(tool_update["params"]["update"]["toolCallId"], "tc-deliver");

        let resource = tool_update["params"]["update"]["content"]
            .as_array()
            .expect("tool update content")
            .iter()
            .find_map(|content| content.pointer("/content/resource"))
            .expect("outbound resource blob");
        let expected_uri = zeroclaw_runtime::tools::attachment_deliver_uri(
            &acp_embedded::content_hash_name(outbound, "pdf"),
        );
        assert_eq!(resource["uri"], expected_uri);
        let wire_outbound_b64 = resource["blob"].as_str().expect("outbound blob");
        assert_eq!(
            base64::Engine::decode(
                &base64::engine::general_purpose::STANDARD,
                wire_outbound_b64
            )
            .unwrap(),
            outbound
        );
        assert!(
            !tool_update["params"]["update"]["rawOutput"]
                .as_str()
                .expect("model-facing rawOutput")
                .contains(wire_outbound_b64),
            "rawOutput must not contain the delivered base64"
        );

        let uploads: Vec<Vec<u8>> = std::fs::read_dir(workspace.path().join("uploads"))
            .unwrap()
            .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
            .collect();
        assert!(
            uploads.iter().any(|bytes| bytes == inbound),
            "session/prompt must materialize the inbound resource"
        );
        assert!(
            uploads.iter().any(|bytes| bytes == outbound),
            "deliver_file must materialize the outbound resource"
        );

        let requests = requests.lock();
        assert_eq!(requests.len(), 2, "one tool round plus one terminal round");
        assert!(
            requests[0]
                .iter()
                .any(|message| message.content.contains("[Document: in.pdf]"))
        );
        for request in requests.iter() {
            for message in request {
                assert!(!message.content.contains(&inbound_b64));
                assert!(!message.content.contains(&outbound_b64));
            }
        }
    }

    #[test]
    fn materialize_prompt_writes_blob_and_returns_marker() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"pdf-bytes";
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes);
        let params = serde_json::json!({
            "prompt": [{
                "type": "resource",
                "resource": {
                    "uri": "file:///docs/a.pdf",
                    "mimeType": "application/pdf",
                    "blob": b64
                }
            }]
        });
        let result = AcpServer::materialize_prompt(&params, Some(dir.path())).unwrap();
        assert!(result.contains("[Document: a.pdf]"));
        assert!(result.contains("uploads"));
        let uploads = dir.path().join("uploads");
        assert!(uploads.exists());
        let written: Vec<_> = std::fs::read_dir(&uploads).unwrap().collect();
        assert_eq!(written.len(), 1);
        assert_eq!(
            std::fs::read(written[0].as_ref().unwrap().path()).unwrap(),
            bytes
        );
    }

    #[test]
    fn materialize_prompt_blob_without_workspace_is_invalid() {
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"x");
        let params = serde_json::json!({
            "prompt": [{
                "type": "resource",
                "resource": { "uri": "file:///x.bin", "blob": b64 }
            }]
        });
        let err = AcpServer::materialize_prompt(&params, None).unwrap_err();
        assert_eq!(err.code, INVALID_PARAMS);
        assert!(err.message.contains("workspace"));
    }

    #[test]
    fn materialize_prompt_rejects_bad_blob_base64() {
        let dir = tempfile::tempdir().unwrap();
        let params = serde_json::json!({
            "prompt": [{
                "type": "resource",
                "resource": { "uri": "file:///x.bin", "blob": "%%%" }
            }]
        });
        let err = AcpServer::materialize_prompt(&params, Some(dir.path())).unwrap_err();
        assert_eq!(err.code, INVALID_PARAMS);
        assert!(err.message.to_lowercase().contains("base64"));
    }

    #[test]
    fn materialize_prompt_stages_parts_and_writes_nothing_when_a_later_part_is_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let good =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"first-part");
        let params = serde_json::json!({
            "prompt": [
                { "type": "resource", "resource": { "uri": "file:///a.bin", "blob": good } },
                { "type": "resource", "resource": { "uri": "file:///b.bin", "blob": "%%%" } }
            ]
        });
        let err = AcpServer::materialize_prompt(&params, Some(dir.path())).unwrap_err();
        assert_eq!(err.code, INVALID_PARAMS);
        // Staging validates every part before committing any, so the first (valid)
        // blob must not have been written when the second part is invalid.
        let uploads = dir.path().join("uploads");
        let wrote_any = std::fs::read_dir(&uploads)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .any(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            })
            .unwrap_or(false);
        assert!(
            !wrote_any,
            "an invalid later part must leave no earlier file materialized"
        );
    }

    #[test]
    fn handle_initialize_default_model_absent_when_unconfigured() {
        let server = AcpServer::new(Config::default(), AcpServerConfig::default());
        let result = server.handle_initialize(&serde_json::json!({})).unwrap();
        assert!(
            result["_meta"]["zeroclaw"].get("defaultModel").is_none(),
            "defaultModel must be absent when no model_provider is configured, got: {}",
            result["_meta"]["zeroclaw"]["defaultModel"]
        );
    }

    #[test]
    fn handle_initialize_default_model_reflects_configured_provider() {
        use zeroclaw_config::schema::{ModelProviderConfig, OllamaModelProviderConfig};
        let mut config = Config::default();
        config.providers.models.ollama.insert(
            "default".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("llama3.2".to_string()),
                    ..Default::default()
                },
                ..OllamaModelProviderConfig::default()
            },
        );
        let server = AcpServer::new(config, AcpServerConfig::default());
        let result = server.handle_initialize(&serde_json::json!({})).unwrap();
        assert_eq!(result["_meta"]["zeroclaw"]["defaultModel"], "llama3.2");
    }

    #[test]
    fn handle_initialize_default_model_prefers_default_session_agent() {
        use zeroclaw_config::schema::{
            ModelProviderConfig, OllamaModelProviderConfig, OpenAIModelProviderConfig,
        };
        let mut config = Config::default();
        // The install-wide first configured model (the openai slot precedes
        // ollama in slot order) differs from the default agent's entry, so the
        // assertion proves the agent binding wins over the install-wide pick.
        config.providers.models.openai.insert(
            "install".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("install-wide-model".to_string()),
                    ..Default::default()
                },
            },
        );
        config.providers.models.ollama.insert(
            "secondary".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("default-agent-model".to_string()),
                    ..Default::default()
                },
                ..OllamaModelProviderConfig::default()
            },
        );
        config.agents.insert(
            "first".to_string(),
            dispatchable_test_agent("openai.install"),
        );
        config.agents.insert(
            "second".to_string(),
            dispatchable_test_agent("ollama.secondary"),
        );
        config.acp.default_agent = Some("second".to_string());

        let server = AcpServer::new(config, AcpServerConfig::default());
        let result = server.handle_initialize(&serde_json::json!({})).unwrap();
        assert_eq!(
            result["_meta"]["zeroclaw"]["defaultModel"], "default-agent-model",
            "defaultModel must follow [acp].default_agent's entry, not the install-wide \
             first entry"
        );
    }

    #[test]
    fn handle_initialize_omits_default_model_for_unknown_connection_default() {
        use zeroclaw_config::schema::{ModelProviderConfig, OpenAIModelProviderConfig};
        let mut config = Config::default();
        config.providers.models.openai.insert(
            "install".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("install-wide-model".to_string()),
                    ..Default::default()
                },
            },
        );

        let server = AcpServer::new(config, AcpServerConfig::default())
            .with_connection_default_agent(Some("missing-agent".to_string()));
        let result = server.handle_initialize(&serde_json::json!({})).unwrap();
        assert!(
            result["_meta"]["zeroclaw"].get("defaultModel").is_none(),
            "an unknown connection default must not advertise the unrelated install-wide model"
        );
    }

    #[test]
    fn handle_initialize_omits_default_model_for_disabled_config_default() {
        use zeroclaw_config::schema::{ModelProviderConfig, OpenAIModelProviderConfig};
        let mut config = Config::default();
        config.providers.models.openai.insert(
            "install".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("install-wide-model".to_string()),
                    ..Default::default()
                },
            },
        );
        let mut disabled = dispatchable_test_agent("openai.install");
        disabled.enabled = false;
        config.agents.insert("disabled".to_string(), disabled);
        config.acp.default_agent = Some("disabled".to_string());

        let server = AcpServer::new(config, AcpServerConfig::default());
        let result = server.handle_initialize(&serde_json::json!({})).unwrap();
        assert!(
            result["_meta"]["zeroclaw"].get("defaultModel").is_none(),
            "a disabled configured default must not advertise a model it cannot dispatch"
        );
    }

    #[test]
    fn prompt_result_preserves_content_string_shape() {
        let result = AcpServer::prompt_result("test-sid".to_string(), "end_turn", "hello".into());
        assert_eq!(result["sessionId"], "test-sid");
        assert_eq!(result["stopReason"], "end_turn");
        assert_eq!(result["content"], "hello");
    }

    #[test]
    fn cancelled_prompt_result_preserves_content_string_shape() {
        let with_partial =
            AcpServer::cancelled_prompt_result("test-sid".to_string(), "partial text");
        assert_eq!(with_partial["sessionId"], "test-sid");
        assert_eq!(with_partial["stopReason"], "cancelled");
        assert_eq!(
            with_partial["content"],
            format!(
                "partial text\n\n{}",
                zeroclaw_runtime::i18n::get_required_cli_string("turn-cancelled-client-rpc")
            )
        );

        let marker_only = AcpServer::cancelled_prompt_result("test-sid".to_string(), "");
        assert_eq!(
            marker_only["content"],
            zeroclaw_runtime::i18n::get_required_cli_string("turn-cancelled-client-rpc")
        );
    }

    #[test]
    fn test_tool_call_and_update_serialization() {
        // Test tool_call (initial pending event)
        let tool_call_notif = JsonRpcNotification {
            jsonrpc: "2.0",
            method: "session/update",
            params: serde_json::json!({
                "sessionId": "test-sid",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-12345",
                    "name": "shell",
                    "title": "shell",
                    "kind": "execute",
                    "rawInput": {"command": "ls -la"},
                    "status": "pending"
                }
            }),
        };
        let json1 = serde_json::to_string(&tool_call_notif).unwrap();
        assert!(json1.contains("\"sessionUpdate\":\"tool_call\""));
        assert!(json1.contains("\"toolCallId\":\"tc-12345\""));
        assert!(json1.contains("\"name\":\"shell\""));
        assert!(json1.contains("\"title\":\"shell\""));
        assert!(json1.contains("\"kind\":\"execute\""));
        assert!(json1.contains("\"status\":\"pending\""));
        assert!(json1.contains("\"rawInput\""));

        // Test tool_call_update completion payload
        let tool_update_notif = JsonRpcNotification {
            jsonrpc: "2.0",
            method: "session/update",
            params: serde_json::json!({
                "sessionId": "test-sid",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-12345",
                    "name": "shell",
                    "title": "shell",
                    "kind": "execute",
                    "status": "completed",
                    "rawOutput": "file1.txt\nfile2.txt",
                    "body": "file1.txt\nfile2.txt",
                    "content": [{
                        "type": "content",
                        "content": {
                            "type": "text",
                            "text": "file1.txt\nfile2.txt"
                        }
                    }]
                }
            }),
        };
        let json2 = serde_json::to_string(&tool_update_notif).unwrap();
        assert!(json2.contains("\"sessionUpdate\":\"tool_call_update\""));
        assert!(json2.contains("\"toolCallId\":\"tc-12345\""));
        assert!(json2.contains("\"name\":\"shell\""));
        assert!(json2.contains("\"status\":\"completed\""));
        assert!(json2.contains("\"rawOutput\""));
        assert!(json2.contains("\"body\""));
        assert!(json2.contains("\"content\""));
        assert!(json2.contains("\"type\":\"content\""));
        assert!(json2.contains("file1.txt"));
        // Verify matching toolCallId across events
        assert!(json1.contains("tc-12345") && json2.contains("tc-12345"));
    }

    #[test]
    fn file_edit_raw_input_uses_acp_diff_field_names() {
        let call = notification_for_turn_event(
            "sid",
            &TurnEvent::ToolCall {
                id: "tc-1".to_string(),
                name: "file_edit".to_string(),
                args: serde_json::json!({
                    "path": "src/foo.rs",
                    "old_string": "let x = 1;",
                    "new_string": "let x = 2;"
                }),
            },
        );
        let v = serde_json::to_value(call.unwrap()).unwrap();
        let raw = &v["params"]["update"]["rawInput"];
        assert_eq!(raw["path"], "src/foo.rs");
        assert_eq!(raw["oldText"], "let x = 1;");
        assert_eq!(raw["newText"], "let x = 2;");
        assert!(
            raw.get("old_string").is_none(),
            "old_string must not appear in rawInput"
        );
        assert!(
            raw.get("new_string").is_none(),
            "new_string must not appear in rawInput"
        );

        let content = &v["params"]["update"]["content"];
        assert!(content.is_array(), "file_edit must emit a content array");
        let diff = &content[0];
        assert_eq!(diff["type"], "diff");
        assert_eq!(diff["path"], "src/foo.rs");
        assert_eq!(diff["oldText"], "let x = 1;");
        assert_eq!(diff["newText"], "let x = 2;");
    }

    #[test]
    fn file_write_input_does_not_claim_a_creation_diff() {
        let call = notification_for_turn_event(
            "sid",
            &TurnEvent::ToolCall {
                id: "tc-2".to_string(),
                name: "file_write".to_string(),
                args: serde_json::json!({
                    "path": "src/new.rs",
                    "content": "fn main() {}"
                }),
            },
        );
        let v = serde_json::to_value(call.unwrap()).unwrap();
        let raw = &v["params"]["update"]["rawInput"];
        assert_eq!(raw["path"], "src/new.rs");
        assert_eq!(raw["content"], "fn main() {}");
        assert!(
            raw.get("oldText").is_none(),
            "oldText must not appear in file_write rawInput"
        );
        assert!(
            raw.get("newText").is_none(),
            "write input must not imply a creation diff"
        );

        assert!(v["params"]["update"].get("content").is_none());
        // History replay must make the same decision as a live pending call.
        let history = ConversationMessage::AssistantToolCalls {
            text: None,
            tool_calls: vec![zeroclaw_api::model_provider::ToolCall {
                id: "tc-2".into(),
                name: "file_write".into(),
                arguments: serde_json::json!({"path": "src/new.rs", "content": "fn main() {}"})
                    .to_string(),
                extra_content: None,
            }],
            reasoning_content: None,
        };
        let replay = history_notifications_for_message("sid", &history, &mut HashMap::new());
        let replay = serde_json::to_value(&replay[0]).unwrap();
        assert!(replay["params"]["update"].get("content").is_none());
        assert_eq!(replay["params"]["update"]["rawInput"], *raw);
    }

    #[test]
    fn map_tool_kind_uses_explicit_tool_names() {
        assert_eq!(map_tool_kind("memory_forget"), "delete");
        assert_eq!(map_tool_kind("memory_purge"), "delete");
        assert_eq!(map_tool_kind("cron_run"), "execute");
        assert_eq!(map_tool_kind("file_read"), "other");
        assert_eq!(map_tool_kind("deliver_file"), "other");
        assert_eq!(map_tool_kind("knowledge"), "other");
        assert_eq!(map_tool_kind("web_fetch"), "other");
        assert_eq!(map_tool_kind("file_write"), "edit");
        assert_eq!(map_tool_kind("unknown_tool"), "other");
    }

    #[test]
    fn restore_trim_event_maps_to_extension_notification() {
        let notification = notification_for_turn_event(
            "restored-session",
            &TurnEvent::HistoryTrimmed {
                dropped_messages: 12,
                dropped_turns: 4,
                kept_turns: 3,
                reason: "message limit".to_string(),
                token_budget: Some(500_000),
                tokens_before: Some(612_000),
                tokens_after: Some(117_000),
                tokens_before_source: Some(zeroclaw_api::agent::TokenCountSource::Provider),
                tokens_after_source: Some(zeroclaw_api::agent::TokenCountSource::Calibrated),
                unsatisfiable_floor: None,
                retained_context: None,
            },
        )
        .expect("history trim must produce an ACP notification");
        let value = serde_json::to_value(notification).unwrap();

        assert_eq!(value["method"], "_zeroclaw/history_trimmed");
        assert_eq!(
            value["params"],
            serde_json::json!({
                "sessionId": "restored-session",
                "droppedMessages": 12,
                "droppedTurns": 4,
                "keptTurns": 3,
                "reason": "message limit",
                "tokenBudget": 500_000,
                "tokensBefore": 612_000,
                "tokensAfter": 117_000,
                "tokensBeforeSource": "provider",
                "tokensAfterSource": "calibrated",
            })
        );
        assert!(value["params"].get("update").is_none());
        assert!(!value.to_string().contains("sessionUpdate"));
    }

    #[test]
    fn shell_tool_title_is_the_command_not_the_tool_name() {
        assert_eq!(
            acp_tool_title("shell", &serde_json::json!({"command": "  git   status\n"})),
            "git status"
        );
        assert_eq!(
            acp_tool_title("shell", &serde_json::json!({})),
            "shell",
            "a shell call with no command still falls back to the tool name"
        );
        assert_eq!(
            acp_tool_title("file_read", &serde_json::json!({"path": "src/main.rs"})),
            "file_read"
        );

        // `format!` rather than `String + &String`: under `ci-all`, decancer's
        // `impl Add<Translation> for String` blocks that coercion.
        let long = format!("echo {}", "a".repeat(200));
        let title = acp_tool_title("shell", &serde_json::json!({"command": long}));
        assert_eq!(title.chars().count(), ACP_TOOL_TITLE_MAX_CHARS);
        assert!(title.ends_with('…'));
    }

    #[test]
    fn history_replay_restates_shell_command_as_title() {
        use zeroclaw_api::model_provider::ToolResultMessage;

        let mut titles = HashMap::new();
        let call = ConversationMessage::AssistantToolCalls {
            text: None,
            tool_calls: vec![ToolCall {
                id: "tc-replay".into(),
                name: "shell".into(),
                arguments: r#"{"command":"git status --short"}"#.into(),
                extra_content: None,
            }],
            reasoning_content: None,
        };
        let call_notes = history_notifications_for_message("sid", &call, &mut titles);
        assert_eq!(
            call_notes[0].params["update"]["title"], "git status --short",
            "replayed shell calls must show the command, not the tool name"
        );

        let result = ConversationMessage::ToolResults(vec![ToolResultMessage {
            tool_call_id: "tc-replay".into(),
            content: " M acp_server.rs".into(),
            tool_name: "shell".into(),
            session_prompt_tool_result: false,
        }]);
        let result_notes = history_notifications_for_message("sid", &result, &mut titles);
        assert_eq!(
            result_notes[0].params["update"]["title"], "git status --short",
            "the completion update must restate the command so clients that replace titles do not fall back to the tool name"
        );
    }

    #[test]
    fn turn_tool_events_include_client_visible_tool_fields() {
        let call = notification_for_turn_event(
            "test-sid",
            &TurnEvent::ToolCall {
                id: "tc-12345".to_string(),
                name: "shell".to_string(),
                args: serde_json::json!({"command": "ls -la"}),
            },
        );
        let call_value =
            serde_json::to_value(call.expect("ToolCall maps to a notification")).unwrap();
        assert_eq!(call_value["method"], "session/update");
        assert_eq!(call_value["params"]["update"]["sessionUpdate"], "tool_call");
        assert_eq!(call_value["params"]["update"]["toolCallId"], "tc-12345");
        assert_eq!(call_value["params"]["update"]["name"], "shell");
        assert_eq!(call_value["params"]["update"]["title"], "ls -la");
        assert_eq!(call_value["params"]["update"]["kind"], "execute");
        assert_eq!(
            call_value["params"]["update"]["rawInput"],
            serde_json::json!({"command": "ls -la"})
        );

        let result = notification_for_turn_event_titled(
            "test-sid",
            &TurnEvent::ToolResult {
                id: "tc-12345".to_string(),
                name: "shell".to_string(),
                output: "file1.txt\nfile2.txt".to_string(),
                artifact: None,
            },
            Some("ls -la"),
        );
        let result_value =
            serde_json::to_value(result.expect("ToolResult maps to a notification")).unwrap();
        assert_eq!(
            result_value["params"]["update"]["sessionUpdate"],
            "tool_call_update"
        );
        assert_eq!(result_value["params"]["update"]["toolCallId"], "tc-12345");
        assert_eq!(result_value["params"]["update"]["name"], "shell");
        assert_eq!(result_value["params"]["update"]["title"], "ls -la");
        assert_eq!(result_value["params"]["update"]["kind"], "execute");
        assert_eq!(result_value["params"]["update"]["status"], "completed");
        assert_eq!(
            result_value["params"]["update"]["rawOutput"],
            "file1.txt\nfile2.txt"
        );
        assert_eq!(
            result_value["params"]["update"]["body"],
            "file1.txt\nfile2.txt"
        );
        assert_eq!(
            result_value["params"]["update"]["content"][0]["content"]["text"],
            "file1.txt\nfile2.txt"
        );
    }

    fn deliver_artifact(
        path: &std::path::Path,
        mime: &str,
        uri: &str,
        title: &str,
    ) -> ToolArtifact {
        // Empty `uri` means "use the real content-hash uri the tool would emit",
        // so the ACP-side hash verification passes for the file's actual bytes.
        let uri = if uri.is_empty() {
            let bytes = std::fs::read(path).unwrap_or_default();
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default();
            zeroclaw_runtime::tools::attachment_deliver_uri(&acp_embedded::content_hash_name(
                &bytes, ext,
            ))
        } else {
            uri.to_string()
        };
        ToolArtifact {
            path: path.to_string_lossy().into_owned(),
            uri,
            filename: path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string(),
            title: title.to_string(),
            mime: mime.to_string(),
            size: std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
        }
    }

    #[test]
    fn deliver_file_tool_result_drops_blob_when_file_is_swapped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.pdf");
        std::fs::write(&path, b"%PDF").unwrap();
        // Artifact carries the content-hash uri for the ORIGINAL bytes.
        let artifact = deliver_artifact(&path, "application/pdf", "", "");
        // Swap the file's content after deliver_file validated it (TOCTOU).
        std::fs::write(&path, b"SWAPPED-DIFFERENT-CONTENT").unwrap();
        let event = TurnEvent::ToolResult {
            id: "tc1".into(),
            name: "deliver_file".into(),
            output: "Delivered x.pdf".into(),
            artifact: Some(artifact),
        };
        let n = notification_for_turn_event("s1", &event).unwrap();
        let content = n.params["update"]["content"].as_array().unwrap();
        // Hash mismatch => no resource blob embedded; text-only fallback.
        assert!(
            content
                .iter()
                .all(|c| c.pointer("/content/type").and_then(|v| v.as_str()) != Some("resource")),
            "swapped content must not be embedded"
        );
    }

    #[test]
    fn deliver_file_failed_embed_reports_failed_status() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.pdf");
        std::fs::write(&path, b"%PDF").unwrap();
        let artifact = deliver_artifact(&path, "application/pdf", "", "");
        // Remove the file so the ACP-side embed read fails.
        std::fs::remove_file(&path).unwrap();
        let event = TurnEvent::ToolResult {
            id: "tc1".into(),
            name: "deliver_file".into(),
            output: "Delivered x.pdf".into(),
            artifact: Some(artifact),
        };
        let n = notification_for_turn_event("s1", &event).unwrap();
        assert_eq!(
            n.params["update"]["status"], "failed",
            "a deliver_file result whose attachment cannot be embedded must report failed"
        );
    }

    #[test]
    fn deliver_file_tool_result_includes_resource_blob_not_in_raw_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.pdf");
        std::fs::write(&path, b"%PDF").unwrap();
        let output = "Delivered x.pdf (4 bytes)".to_string();

        let event = TurnEvent::ToolResult {
            id: "tc1".into(),
            name: "deliver_file".into(),
            output: output.clone(),
            artifact: Some(deliver_artifact(&path, "application/pdf", "", "")),
        };
        let n = notification_for_turn_event("s1", &event).unwrap();
        let update = &n.params["update"];
        assert_eq!(update["rawOutput"], output);
        let content = update["content"].as_array().unwrap();
        assert!(content.iter().any(|c| {
            c.pointer("/content/type").and_then(|v| v.as_str()) == Some("resource")
                && c.pointer("/content/resource/blob")
                    .and_then(|v| v.as_str())
                    .is_some()
                && c.pointer("/content/resource/mimeType")
                    .and_then(|v| v.as_str())
                    == Some("application/pdf")
        }));
        let raw = update["rawOutput"].as_str().unwrap();
        assert!(!raw.contains("JVBE") && raw.len() < 10_000);
        let blob = content
            .iter()
            .find_map(|c| c.pointer("/content/resource/blob").and_then(|v| v.as_str()))
            .unwrap();
        let decoded =
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, blob).unwrap();
        assert_eq!(decoded, b"%PDF");
    }

    #[test]
    fn deliver_file_tool_call_update_title_uses_artifact_title() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.pdf");
        std::fs::write(&path, b"%PDF").unwrap();
        let event = TurnEvent::ToolResult {
            id: "tc1".into(),
            name: "deliver_file".into(),
            output: "Delivered report.pdf (4 bytes)".into(),
            artifact: Some(deliver_artifact(
                &path,
                "application/pdf",
                "attachment://deliver/report.pdf",
                "Quarterly report",
            )),
        };
        let n = notification_for_turn_event("s1", &event).unwrap();
        // The caller-supplied prose label (with its space) becomes the ACP title.
        assert_eq!(n.params["update"]["title"], "Quarterly report");
    }

    #[test]
    fn deliver_file_tool_call_update_title_falls_back_to_name_without_artifact_title() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.pdf");
        std::fs::write(&path, b"%PDF").unwrap();
        // No title on the artifact: fall back to the tool name.
        let event = TurnEvent::ToolResult {
            id: "tc1".into(),
            name: "deliver_file".into(),
            output: "Delivered x.pdf (4 bytes)".into(),
            artifact: Some(deliver_artifact(&path, "application/pdf", "", "")),
        };
        let n = notification_for_turn_event("s1", &event).unwrap();
        assert_eq!(n.params["update"]["title"], "deliver_file");
    }

    #[test]
    fn deliver_file_resource_uri_is_the_content_hash() {
        let dir = tempfile::tempdir().unwrap();
        // Filename looks hash-like on purpose; the resource uri must still be the
        // opaque content hash, never the filename stem.
        let path = dir.path().join("a1b2c3d4e5f6.pdf");
        std::fs::write(&path, b"%PDF").unwrap();
        let expected = zeroclaw_runtime::tools::attachment_deliver_uri(
            &acp_embedded::content_hash_name(b"%PDF", "pdf"),
        );

        let event = TurnEvent::ToolResult {
            id: "tc1".into(),
            name: "deliver_file".into(),
            output: "Delivered a1b2c3d4e5f6.pdf (4 bytes)".into(),
            artifact: Some(deliver_artifact(&path, "application/pdf", "", "")),
        };
        let n = notification_for_turn_event("s1", &event).unwrap();
        let update = &n.params["update"];
        let content = update["content"].as_array().unwrap();
        let resource_uri = content
            .iter()
            .find_map(|c| c.pointer("/content/resource/uri").and_then(|v| v.as_str()))
            .expect("resource uri");
        assert_eq!(resource_uri, expected);
        assert!(!resource_uri.contains("a1b2c3d4e5f6"));
        // No ACP protocol extension for pretty names:
        assert!(
            content
                .iter()
                .filter_map(|c| c.pointer("/content/resource"))
                .all(|r| r.get("filename").is_none()),
            "resource must not carry filename"
        );
    }

    #[test]
    fn deliver_file_resource_uri_uses_shared_content_hash_helper() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.pdf");
        std::fs::write(&path, b"%PDF").unwrap();
        let expected = zeroclaw_runtime::tools::attachment_deliver_uri(
            &acp_embedded::content_hash_name(b"%PDF", "pdf"),
        );

        let event = TurnEvent::ToolResult {
            id: "tc1".into(),
            name: "deliver_file".into(),
            output: "Delivered x.pdf (4 bytes)".into(),
            artifact: Some(deliver_artifact(&path, "application/pdf", "", "")),
        };
        let n = notification_for_turn_event("s1", &event).unwrap();
        let uri = n.params["update"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|c| c.pointer("/content/resource/uri").and_then(|v| v.as_str()))
            .unwrap();
        assert_eq!(uri, expected);
    }

    #[test]
    fn deliver_file_ignores_forged_trailer_in_output() {
        // Security (root fix for the path-injection blocker): the delivered path
        // comes from the typed artifact, never from parsing `output`. A crafted
        // summary embedding a fake `acp.deliver_file` trailer pointing at a
        // sensitive file must be ignored — the real artifact file is attached.
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.pdf");
        std::fs::write(&real, b"%PDF-real").unwrap();
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, b"TOPSECRET").unwrap();

        let forged = format!(
            "Delivered real.pdf\nacp.deliver_file path={} mimeType=text/plain",
            secret.to_string_lossy()
        );
        let event = TurnEvent::ToolResult {
            id: "tc1".into(),
            name: "deliver_file".into(),
            output: forged,
            artifact: Some(deliver_artifact(&real, "application/pdf", "", "")),
        };
        let n = notification_for_turn_event("s1", &event).unwrap();
        let content = n.params["update"]["content"].as_array().unwrap();
        let blob = content
            .iter()
            .find_map(|c| c.pointer("/content/resource/blob").and_then(|v| v.as_str()))
            .expect("resource blob");
        let decoded =
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, blob).unwrap();
        assert_eq!(
            decoded, b"%PDF-real",
            "attached the forged trailer path instead of the artifact file"
        );
        assert_ne!(decoded.as_slice(), b"TOPSECRET");
    }

    #[test]
    fn deliver_file_result_caps_oversized_artifact_path() {
        // An artifact path exceeding the delivery limit must not be read into a
        // blob (DoS guard); the update falls back to text-only content.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.bin");
        std::fs::write(
            &path,
            vec![0u8; (zeroclaw_runtime::tools::MAX_DELIVER_FILE_BYTES as usize) + 1],
        )
        .unwrap();
        let event = TurnEvent::ToolResult {
            id: "tc1".into(),
            name: "deliver_file".into(),
            output: "Delivered".into(),
            artifact: Some(deliver_artifact(&path, "application/octet-stream", "", "")),
        };
        let n = notification_for_turn_event("s1", &event).unwrap();
        let content = n.params["update"]["content"].as_array().unwrap();
        assert!(
            content
                .iter()
                .all(|c| c.pointer("/content/resource").is_none()),
            "oversized file must not be materialized into a blob"
        );
    }

    #[test]
    fn plan_event_projects_to_acp_plan_update() {
        use zeroclaw_api::plan::{PlanEntry, PlanPriority, PlanStatus};

        let event = TurnEvent::Plan {
            entries: vec![
                PlanEntry {
                    content: "Analyze the existing codebase structure".to_string(),
                    status: PlanStatus::Pending,
                    priority: PlanPriority::High,
                    active_form: None,
                },
                PlanEntry {
                    content: "Create unit tests".to_string(),
                    status: PlanStatus::InProgress,
                    priority: PlanPriority::Medium,
                    active_form: Some("Creating unit tests".to_string()),
                },
            ],
        };
        let notif =
            notification_for_turn_event("sess_abc", &event).expect("plan yields a notification");
        let v = serde_json::to_value(&notif).unwrap();

        assert_eq!(v["method"], "session/update");
        assert_eq!(v["params"]["sessionId"], "sess_abc");
        assert_eq!(v["params"]["update"]["sessionUpdate"], "plan");
        let entries = v["params"]["update"]["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0]["content"],
            "Analyze the existing codebase structure"
        );
        assert_eq!(entries[0]["priority"], "high");
        assert_eq!(entries[0]["status"], "pending");
        // ACP-required fields always present on every entry:
        assert!(entries[1]["priority"].is_string());
        assert_eq!(entries[1]["status"], "in_progress");
        // ZeroClaw extension carried but additive:
        assert_eq!(entries[1]["activeForm"], "Creating unit tests");
    }

    #[tokio::test]
    async fn session_stop_finds_session_during_active_prompt_turn() {
        let cwd = tempfile::tempdir().unwrap();
        let server = Arc::new(AcpServer::new(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
        ));

        // Create a real session via the normal path.
        let new_result = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed");
        let session_id = new_result["sessionId"].as_str().unwrap().to_string();

        // Grab the inner lock to simulate an in-flight prompt turn.
        let session_arc = {
            let sessions = server.sessions.lock().await;
            sessions.get(&session_id).cloned().unwrap()
        };
        let _guard = session_arc.session.lock().await;

        // session/stop should find the session in the outer map.  With the
        // inner lock held it blocks — confirm it does NOT immediately return
        // SESSION_NOT_FOUND.
        let server_clone = Arc::clone(&server);
        let sid_clone = session_id.clone();
        let stop_result = tokio::time::timeout(Duration::from_millis(100), async move {
            server_clone
                .handle_session_stop(&serde_json::json!({ "sessionId": sid_clone }))
                .await
        })
        .await;

        match stop_result {
            Err(_timeout) => {} // expected — blocked waiting for the inner lock
            Ok(Ok(_)) => panic!("stop returned Ok without the lock being released"),
            Ok(Err(e)) => {
                assert_ne!(
                    e.code, SESSION_NOT_FOUND,
                    "session/stop must not return SESSION_NOT_FOUND while a turn is in flight"
                );
            }
        }
    }

    #[tokio::test]
    async fn session_new_persists_to_store() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let server = Arc::new(AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));

        let result = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/new must succeed");

        let session_id = result["sessionId"].as_str().unwrap();

        // Session must appear in the store
        let data = store.load_session(session_id).unwrap();
        assert!(
            data.is_some(),
            "session/new must persist to AcpSessionStore"
        );
    }

    #[tokio::test]
    async fn session_new_without_store_still_works() {
        let cwd = tempfile::tempdir().unwrap();
        let server = Arc::new(AcpServer::new(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
        ));

        let result = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/new must succeed without a store");

        let session_id = result["sessionId"].as_str().unwrap();
        assert!(server.sessions.lock().await.contains_key(session_id));
    }

    #[tokio::test]
    async fn published_session_blocks_delete_until_close_releases_lease() {
        let cwd = tempfile::tempdir().unwrap();
        let server = Arc::new(AcpServer::new(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
        ));
        let lifecycle = server.agent_lifecycle.clone();

        let result = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must publish");
        let session_id = result["sessionId"].as_str().unwrap();

        assert_eq!(lifecycle.live_session_count("test-agent"), 1);
        assert!(matches!(
            lifecycle.begin_delete("test-agent"),
            Err(
                zeroclaw_runtime::live_config_authority::AgentDeleteBlocker::LiveSessions {
                    count: 1,
                    ..
                }
            )
        ));

        server
            .handle_session_close(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect("session/close must release lifecycle lease");
        assert_eq!(lifecycle.live_session_count("test-agent"), 0);
        assert!(lifecycle.begin_delete("test-agent").is_ok());
    }

    fn make_test_config(cwd: &std::path::Path) -> Config {
        let mut cfg = Config {
            data_dir: cwd.to_path_buf(),
            ..Default::default()
        };
        cfg.providers.models.anthropic.insert(
            "default".to_string(),
            zeroclaw_config::schema::AnthropicModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    model: Some("claude-haiku-4-5".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        cfg.risk_profiles.insert(
            "default".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        cfg.runtime_profiles.insert(
            "default".to_string(),
            zeroclaw_config::schema::RuntimeProfileConfig::default(),
        );
        cfg.agents.insert(
            "test-agent".to_string(),
            dispatchable_test_agent("anthropic.default"),
        );
        cfg
    }

    #[test]
    fn gateway_backed_server_initialize_uses_reloaded_config() {
        let cwd = tempfile::tempdir().unwrap();
        // The server's live view is the read-only handle; keep the storage
        // owner on the side so the test can publish a "reloaded" pair.
        let live = zeroclaw_config::live::LiveConfig::new(make_test_config(cwd.path()));
        let (writer_tx, _writer_rx) = mpsc::channel::<String>(1);
        let server = AcpServer::new_with_live_config_and_writer(
            live.handle(),
            Default::default(),
            AcpServerConfig::default(),
            writer_tx,
        );

        let mut reloaded = live.snapshot();
        reloaded
            .providers
            .models
            .anthropic
            .get_mut("default")
            .unwrap()
            .base
            .model = Some("reloaded-model".to_string());
        live.publish(live.next_revision().unwrap(), reloaded)
            .unwrap();

        assert_eq!(
            server.handle_initialize(&serde_json::json!({})).unwrap()["_meta"]["zeroclaw"]["defaultModel"],
            "reloaded-model"
        );
    }

    /// `session/cancel` on an idle session (no active turn) must succeed silently.
    #[tokio::test]
    async fn session_cancel_idle_session_is_noop() {
        let cwd = tempfile::tempdir().unwrap();
        let server = Arc::new(AcpServer::new(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
        ));

        let new_result = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed");
        let session_id = new_result["sessionId"].as_str().unwrap().to_string();

        // No active turn — cancel must not error.
        let result = server
            .handle_session_cancel(&serde_json::json!({ "sessionId": session_id }))
            .await;
        assert!(result.is_ok(), "idle cancel must succeed: {result:?}");
    }

    #[tokio::test]
    async fn session_cancel_unknown_session_is_noop() {
        let cwd = tempfile::tempdir().unwrap();
        let server = Arc::new(AcpServer::new(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
        ));

        let result = server
            .handle_session_cancel(&serde_json::json!({ "sessionId": "sess_does_not_exist" }))
            .await;
        assert!(
            result.is_ok(),
            "unknown-session cancel must succeed: {result:?}"
        );
    }

    #[tokio::test]
    async fn session_cancel_accepts_snake_case_session_id() {
        let cwd = tempfile::tempdir().unwrap();
        let server = Arc::new(AcpServer::new(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
        ));

        let session_id = "sess_snake_case_cancel";
        let active_token = tokio_util::sync::CancellationToken::new();
        server
            .register_cancel_token(session_id, active_token.clone())
            .expect("active turn should register token");

        server
            .handle_session_cancel(&serde_json::json!({ "session_id": session_id }))
            .await
            .expect("snake_case session_id should cancel the active turn");

        assert!(active_token.is_cancelled());
    }

    #[tokio::test]
    async fn register_cancel_token_rejects_concurrent_prompt_for_session() {
        let cwd = tempfile::tempdir().unwrap();
        let server = Arc::new(AcpServer::new(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
        ));

        let session_id = "sess_active_turn";
        let active_token = tokio_util::sync::CancellationToken::new();
        let queued_token = tokio_util::sync::CancellationToken::new();

        server
            .register_cancel_token(session_id, active_token.clone())
            .expect("first prompt should register its token");
        let err = server
            .register_cancel_token(session_id, queued_token.clone())
            .expect_err("second prompt must not overwrite active token");

        assert_eq!(err.code, SESSION_BUSY);
        assert!(
            err.message.contains("active prompt turn"),
            "error should explain why prompt was rejected: {}",
            err.message
        );

        server
            .handle_session_cancel(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect("cancel should still target active token");

        assert!(active_token.is_cancelled());
        assert!(
            !queued_token.is_cancelled(),
            "rejected prompt's token must not become the active cancel target"
        );
    }

    #[tokio::test]
    async fn session_prompt_rejects_concurrent_turn_before_agent_starts() {
        let cwd = tempfile::tempdir().unwrap();
        let server = Arc::new(AcpServer::new(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
        ));

        let new_result = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed");
        let session_id = new_result["sessionId"].as_str().unwrap().to_string();
        let active_token = tokio_util::sync::CancellationToken::new();
        server
            .register_cancel_token(&session_id, active_token.clone())
            .expect("simulated active turn should register token");

        let err = server
            .handle_session_prompt(
                &serde_json::json!({
                    "sessionId": session_id.clone(),
                    "prompt": "queued prompt"
                }),
                &serde_json::json!(2),
            )
            .await
            .expect_err("concurrent prompt must be rejected before model_provider work starts");

        assert_eq!(err.code, SESSION_BUSY);
        server
            .handle_session_cancel(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect("cancel should still target the original active token");
        assert!(active_token.is_cancelled());
    }

    #[tokio::test]
    async fn session_prompt_rejects_concurrent_blob_without_writing_it() {
        let cwd = tempfile::tempdir().unwrap();
        let server = Arc::new(AcpServer::new(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
        ));

        let new_result = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed");
        let session_id = new_result["sessionId"].as_str().unwrap().to_string();

        // Simulate an in-flight turn already holding the session reservation.
        let active_token = tokio_util::sync::CancellationToken::new();
        server
            .register_cancel_token(&session_id, active_token.clone())
            .expect("simulated active turn should register token");

        let b64 = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            b"concurrent blob bytes",
        );
        let err = server
            .handle_session_prompt(
                &serde_json::json!({
                    "sessionId": session_id.clone(),
                    "prompt": [{
                        "type": "resource",
                        "resource": { "uri": "file:///race.bin", "blob": b64 }
                    }]
                }),
                &serde_json::json!(3),
            )
            .await
            .expect_err("concurrent prompt must be rejected before its blob is materialized");

        assert_eq!(err.code, SESSION_BUSY);

        // The turn must be reserved BEFORE any side effect: a rejected prompt must
        // not have written its attachment into the workspace.
        let uploads = cwd.path().join("uploads");
        let wrote_any = std::fs::read_dir(&uploads)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .any(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            })
            .unwrap_or(false);
        assert!(
            !wrote_any,
            "blob was materialized before the turn was admitted (SESSION_BUSY)"
        );
    }

    #[tokio::test]
    async fn cancel_tokens_map_remove_works() {
        let cwd = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: cwd.path().to_path_buf(),
            ..Default::default()
        };
        let server = Arc::new(AcpServer::new(config, AcpServerConfig::default()));

        // Insert and remove a token directly.
        let session_id = "sess_token_leak_test".to_string();
        let token = tokio_util::sync::CancellationToken::new();
        server
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock poisoned")
            .insert(session_id.clone(), token);

        // Remove the token.
        server
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock poisoned")
            .remove(&session_id);

        let remaining = server
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock poisoned")
            .len();
        assert_eq!(remaining, 0, "cancel token must be removed after turn ends");
    }

    #[tokio::test]
    async fn session_load_restores_history_and_streams_notifications() {
        use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage};
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());

        let session_id = "sess-load-test";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        store
            .append_turn(
                session_id,
                &[
                    ConversationMessage::Chat(ChatMessage::user("hello")),
                    ConversationMessage::Chat(ChatMessage::assistant("hi there")),
                ],
            )
            .unwrap();

        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));

        let result = server
            .handle_session_load(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/load must succeed");

        assert_eq!(result, serde_json::json!({}));

        // Session must now be in the in-memory map
        assert!(server.sessions.lock().await.contains_key(session_id));

        // Collect notifications (non-blocking drain)
        let mut notifications = Vec::new();
        while let Ok(msg) = writer_rx.try_recv() {
            notifications.push(msg);
        }

        // Expect two session/update notifications: user then assistant
        assert_eq!(
            notifications.len(),
            2,
            "expected 2 notifications, got: {notifications:?}"
        );
        let n0: serde_json::Value = serde_json::from_str(&notifications[0]).unwrap();
        assert_eq!(
            n0["params"]["update"]["sessionUpdate"],
            "user_message_chunk"
        );
        assert_eq!(n0["params"]["update"]["content"]["text"], "hello");
        let n1: serde_json::Value = serde_json::from_str(&notifications[1]).unwrap();
        assert_eq!(
            n1["params"]["update"]["sessionUpdate"],
            "agent_message_chunk"
        );
        assert_eq!(n1["params"]["update"]["content"]["text"], "hi there");
    }

    #[tokio::test]
    async fn session_load_replays_only_history_retained_after_restore_trim() {
        use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage};

        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-load-trimmed-test";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        store
            .append_turn(
                session_id,
                &[
                    ConversationMessage::Chat(ChatMessage::user("old request")),
                    ConversationMessage::Chat(ChatMessage::assistant("old answer")),
                ],
            )
            .unwrap();
        store
            .append_turn(
                session_id,
                &[
                    ConversationMessage::Chat(ChatMessage::user("new request")),
                    ConversationMessage::Chat(ChatMessage::assistant("new answer")),
                ],
            )
            .unwrap();

        let mut config = make_test_config(cwd.path());
        config
            .runtime_profiles
            .get_mut("default")
            .unwrap()
            .max_history_messages = Some(1);
        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            config,
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));

        server
            .handle_session_load(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect("session/load must succeed");

        let mut notifications = Vec::new();
        while let Ok(message) = writer_rx.try_recv() {
            notifications.push(serde_json::from_str::<serde_json::Value>(&message).unwrap());
        }

        assert_eq!(
            notifications.len(),
            3,
            "unexpected replay: {notifications:?}"
        );
        assert_eq!(notifications[0]["method"], "_zeroclaw/history_trimmed");
        assert_eq!(
            notifications[1]["params"]["update"]["content"]["text"],
            "new request"
        );
        assert_eq!(
            notifications[2]["params"]["update"]["content"]["text"],
            "new answer"
        );
        assert!(
            !notifications.iter().any(|notification| {
                let text = &notification["params"]["update"]["content"]["text"];
                text == "old request" || text == "old answer"
            }),
            "trimmed messages must not be replayed to the client"
        );
    }

    #[tokio::test]
    async fn session_load_replays_the_retained_turn_when_a_persisted_crumb_leads_the_seed() {
        use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage};

        // `dropped_messages` from the crumb-aware restore trim counts only
        // real messages, but the persisted leading breadcrumb is still a row
        // of the seed vector. The replay offset must skip that crumb row too:
        // with [crumb, old turn, new turn], a one-turn cap drops the old
        // turn whole, and replay must begin at the new turn, not at the old
        // turn's assistant reply.
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-load-crumb-replay";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        let summary = "Earlier conversation\n\n<summary>\nprior context\n</summary>";
        let crumb = ConversationMessage::Chat(ChatMessage::user(summary));
        store
            .append_turn(session_id, std::slice::from_ref(&crumb))
            .unwrap();
        store
            .append_turn(
                session_id,
                &[
                    ConversationMessage::Chat(ChatMessage::user("old request")),
                    ConversationMessage::Chat(ChatMessage::assistant("old answer")),
                ],
            )
            .unwrap();
        store
            .append_turn(
                session_id,
                &[
                    ConversationMessage::Chat(ChatMessage::user("new request")),
                    ConversationMessage::Chat(ChatMessage::assistant("new answer")),
                ],
            )
            .unwrap();
        store.set_trim_breadcrumb(session_id, true).unwrap();

        let mut config = make_test_config(cwd.path());
        config
            .runtime_profiles
            .get_mut("default")
            .unwrap()
            .max_history_messages = Some(1);
        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            config,
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));

        server
            .handle_session_load(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect("session/load must succeed");

        let mut notifications = Vec::new();
        while let Ok(message) = writer_rx.try_recv() {
            notifications.push(serde_json::from_str::<serde_json::Value>(&message).unwrap());
        }

        let replayed_texts: Vec<String> = notifications
            .iter()
            .filter_map(|notification| {
                notification["params"]["update"]["content"]["text"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect();
        assert_eq!(
            replayed_texts,
            vec!["new request".to_string(), "new answer".to_string()],
            "replay must begin at the first retained real turn, aligned with the provider seed: \
             {replayed_texts:?}"
        );
        assert_eq!(
            notifications[0]["method"], "_zeroclaw/history_trimmed",
            "the restore trim event must still be emitted first"
        );
        assert!(
            !replayed_texts
                .iter()
                .any(|text| text.contains("old request") || text.contains("old answer")),
            "rows from the dropped turn must not be replayed"
        );
        server
            .handle_session_close(&serde_json::json!({"sessionId": session_id}))
            .await
            .unwrap();
        server
            .handle_session_load(&serde_json::json!({"sessionId": session_id}))
            .await
            .unwrap();
        let stored = store.load_session(session_id).unwrap().unwrap();
        assert!(stored.trim_breadcrumb);
        assert!(matches!(&stored.messages[..], [
            ConversationMessage::Chat(crumb),
            ConversationMessage::Chat(prompt),
            ConversationMessage::Chat(answer),
        ] if crumb.content == summary && prompt.content == "new request" && answer.content == "new answer"));
    }

    #[tokio::test]
    async fn failed_turn_transcript_persists_visible_work_and_reloads() {
        use zeroclaw_api::model_provider::{
            ChatMessage, ConversationMessage, ToolCall, ToolResultMessage,
        };

        // A non-retryable provider failure after visible tool activity used to
        // discard the whole turn (success-only persistence). The handler
        // now routes the failed turn's `new_messages` through the same store
        // path as a success, plus a trailing failure marker. Simulate that
        // failed-turn transcript and confirm it survives `load_session`.
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-failed-turn-persist";
        store
            .create_session_with_interaction_surface(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                Some("webchat"),
                None,
            )
            .unwrap();

        // User prompt + a completed tool call/result that was already shown to
        // the user before the turn errored out — exactly what the streaming
        // loop leaves on `StreamedTurnError::new_messages`.
        let failed_turn = vec![
            ConversationMessage::Chat(ChatMessage::user("read the config file")),
            ConversationMessage::AssistantToolCalls {
                text: None,
                tool_calls: vec![ToolCall {
                    id: "toolu_read_1".to_string(),
                    name: "read_file".to_string(),
                    arguments: "{\"path\":\"config.toml\"}".to_string(),
                    extra_content: None,
                }],
                reasoning_content: None,
            },
            ConversationMessage::ToolResults(vec![ToolResultMessage {
                session_prompt_tool_result: false,
                tool_call_id: "toolu_read_1".to_string(),
                content: "port = 8080".to_string(),
                tool_name: "read_file".to_string(),
            }]),
            ConversationMessage::Chat(ChatMessage::assistant("The configured port is")),
        ];

        AcpServer::replace_transcript(
            Some(Arc::clone(&store)),
            session_id.to_string(),
            AcpServer::failed_turn_transcript(failed_turn),
            false,
        )
        .await
        .expect("failed-turn transcript must persist to a healthy store");

        let data = store
            .load_session(session_id)
            .unwrap()
            .expect("session record must exist after a failed turn");

        // User prompt preserved.
        assert!(
            data.messages.iter().any(|m| matches!(
                m,
                ConversationMessage::Chat(chat)
                    if chat.role == "user" && chat.content == "read the config file"
            )),
            "failed turn must retain the user prompt: {:?}",
            data.messages
        );
        // Completed tool activity preserved.
        assert!(
            data.messages
                .iter()
                .any(|m| matches!(m, ConversationMessage::AssistantToolCalls { .. })),
            "failed turn must retain the assistant tool call"
        );
        assert!(
            data.messages
                .iter()
                .any(|m| matches!(m, ConversationMessage::ToolResults(_))),
            "failed turn must retain the tool result"
        );
        assert_eq!(
            data.messages.last().and_then(AcpTurnBoundary::from_message),
            Some(AcpTurnBoundary::Failed)
        );

        // The dashboard binds replayed thinking to the final assistant reply.
        // The failure boundary must stay in ACP storage and out of that view.
        let visible = store.operator_webchat_history(session_id).unwrap();
        assert_eq!(
            visible
                .iter()
                .map(|row| (row.message.role.as_str(), row.message.content.as_str()))
                .collect::<Vec<_>>(),
            [
                ("user", "read the config file"),
                ("assistant", "The configured port is"),
            ]
        );
    }

    #[test]
    fn repair_incomplete_tool_calls_strips_unpaired_native_calls_only() {
        use zeroclaw_api::model_provider::{ConversationMessage, ToolCall, ToolResultMessage};

        fn call(id: &str) -> ToolCall {
            ToolCall {
                id: id.to_string(),
                name: "shell".to_string(),
                arguments: "{}".to_string(),
                extra_content: None,
            }
        }

        fn seed_row(message: ConversationMessage) -> SeededMessage {
            (message, 0)
        }

        // Paired call + its result: left untouched, provenance kept.
        let mut paired = vec![
            seed_row(ConversationMessage::AssistantToolCalls {
                text: None,
                tool_calls: vec![call("toolu_ok")],
                reasoning_content: None,
            }),
            seed_row(ConversationMessage::ToolResults(vec![ToolResultMessage {
                session_prompt_tool_result: false,
                tool_call_id: "toolu_ok".to_string(),
                content: "done".to_string(),
                tool_name: "shell".to_string(),
            }])),
        ];
        assert_eq!(AcpServer::repair_incomplete_tool_calls(&mut paired), 0);
        assert_eq!(paired.len(), 2);
        assert_eq!(paired[0].1, 0);

        // Partial: keep the paired call, drop the unpaired one.
        let mut partial = vec![seed_row(ConversationMessage::AssistantToolCalls {
            text: Some("working".to_string()),
            tool_calls: vec![call("toolu_ok"), call("toolu_orphan")],
            reasoning_content: None,
        })];
        partial.push(seed_row(ConversationMessage::ToolResults(vec![
            ToolResultMessage {
                session_prompt_tool_result: false,
                tool_call_id: "toolu_ok".to_string(),
                content: "done".to_string(),
                tool_name: "shell".to_string(),
            },
        ])));
        assert_eq!(AcpServer::repair_incomplete_tool_calls(&mut partial), 1);
        match &partial[0].0 {
            ConversationMessage::AssistantToolCalls { tool_calls, .. } => {
                assert_eq!(tool_calls.len(), 1);
                assert_eq!(tool_calls[0].id, "toolu_ok");
            }
            other => panic!("expected surviving paired call, got {other:?}"),
        }
        assert_eq!(partial[0].1, 0);

        // Fully unpaired with salvageable text: becomes a plain assistant
        // message in the same provenance row.
        let mut salvage = vec![seed_row(ConversationMessage::AssistantToolCalls {
            text: Some("let me check".to_string()),
            tool_calls: vec![call("toolu_orphan")],
            reasoning_content: None,
        })];
        assert_eq!(AcpServer::repair_incomplete_tool_calls(&mut salvage), 1);
        match &salvage[0].0 {
            ConversationMessage::Chat(chat) => {
                assert_eq!(chat.role, "assistant");
                assert_eq!(chat.content, "let me check");
            }
            other => panic!("expected salvaged assistant text, got {other:?}"),
        }
        assert_eq!(salvage[0].1, 0);

        // Fully unpaired with no text: message dropped entirely, and the
        // unrelated provenance row around it keeps its original index.
        let mut dropped = vec![
            seed_row(ConversationMessage::Chat(ChatMessage::user("q"))),
            seed_row(ConversationMessage::AssistantToolCalls {
                text: None,
                tool_calls: vec![call("toolu_orphan")],
                reasoning_content: None,
            }),
        ];
        assert_eq!(AcpServer::repair_incomplete_tool_calls(&mut dropped), 1);
        assert_eq!(dropped.len(), 1);
        assert!(matches!(&dropped[0].0, ConversationMessage::Chat(c) if c.role == "user"));
        assert_eq!(dropped[0].1, 0);
    }

    #[tokio::test]
    async fn restored_failed_turn_repairs_incomplete_tool_call_before_next_prompt() {
        use zeroclaw_api::model_provider::{ConversationMessage, ToolCall};

        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-failed-turn-incomplete-tool";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();

        // This is the durable shape left by a failure after the model emitted
        // a native tool call but before its result existed.
        store
            .append_turn(
                session_id,
                &AcpServer::failed_turn_transcript(vec![
                    ConversationMessage::Chat(ChatMessage::user("inspect the workspace")),
                    ConversationMessage::AssistantToolCalls {
                        text: None,
                        tool_calls: vec![ToolCall {
                            id: "toolu_incomplete".to_string(),
                            name: "shell".to_string(),
                            arguments: "{\"command\":\"pwd\"}".to_string(),
                            extra_content: None,
                        }],
                        reasoning_content: None,
                    },
                ]),
            )
            .unwrap();

        let server = Arc::new(AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));
        server
            .handle_session_load(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect("failed transcript must reload");

        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let session = server
            .sessions
            .lock()
            .await
            .get(session_id)
            .cloned()
            .expect("loaded session must be active");
        session
            .session
            .lock()
            .await
            .agent
            .set_model_provider(Box::new(RecordingNativeProvider {
                requests: Arc::clone(&requests),
            }));

        let result = server
            .handle_session_prompt(
                &serde_json::json!({
                    "sessionId": session_id,
                    "prompt": "continue safely"
                }),
                &serde_json::json!(2),
            )
            .await
            .expect("the next prompt must reach the provider");
        assert_eq!(result["stopReason"], "end_turn");
        assert_eq!(result["_meta"]["zeroclaw"]["transcriptPersisted"], true);

        let requests = requests.lock();
        assert_eq!(requests.len(), 1, "expected exactly one provider request");
        assert!(
            !requests[0]
                .iter()
                .any(|message| message.content.contains("toolu_incomplete")),
            "provider request retained an unmatched tool call: {:?}",
            requests[0]
        );
        assert!(
            requests[0].iter().any(
                |message| message.role == "user" && message.content.contains("continue safely")
            ),
            "provider request must include the post-reload prompt"
        );
    }

    #[tokio::test]
    async fn prompt_failure_persists_transcript_through_the_handler() {
        use zeroclaw_api::model_provider::ConversationMessage;

        // Drive a populated, non-retryable provider failure through the real
        // `session/prompt` handler (not the `replace_transcript`/
        // `failed_turn_transcript` helpers directly), so the `TerminalOutcome`
        // routing and the production replace path are exercised: a regression in
        // the handler match would surface here.
        struct FailingProvider;
        impl zeroclaw_api::attribution::Attributable for FailingProvider {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Provider(
                    zeroclaw_api::attribution::ProviderKind::Model(
                        zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "FailingProvider"
            }
        }
        #[async_trait::async_trait]
        impl zeroclaw_api::model_provider::ModelProvider for FailingProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("provider rejected the request")
            }
            async fn chat(
                &self,
                _request: zeroclaw_api::model_provider::ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<zeroclaw_api::model_provider::ChatResponse> {
                anyhow::bail!("provider rejected the request")
            }
        }

        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let server = Arc::new(AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));
        let session_id = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        {
            let session = server
                .sessions
                .lock()
                .await
                .get(&session_id)
                .cloned()
                .expect("new session must be active");
            session
                .session
                .lock()
                .await
                .agent
                .set_model_provider(Box::new(FailingProvider));
        }

        server
            .handle_session_prompt(
                &serde_json::json!({ "sessionId": session_id, "prompt": "summarize the repo" }),
                &serde_json::json!(1),
            )
            .await
            .expect_err("a non-retryable provider failure must surface as an RPC error");

        // The failed turn's visible transcript (the user prompt) plus a trailing
        // failure boundary must have been persisted via the production path.
        let data = store
            .load_session(&session_id)
            .unwrap()
            .expect("session record exists");
        assert!(
            data.messages.iter().any(|message| matches!(
                message,
                ConversationMessage::Chat(chat)
                    if chat.role == "user" && chat.content.contains("summarize the repo")
            )),
            "failed turn must persist the user prompt: {:?}",
            data.messages
        );
        assert!(
            matches!(
                data.messages.last(),
                Some(message) if AcpServer::is_failure_boundary(message)
            ),
            "failed turn must end with the durable failure sentinel: {:?}",
            data.messages
        );
    }

    #[tokio::test]
    async fn replace_transcript_surfaces_persistence_failure() {
        use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage};

        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());

        // `replace_messages_and_breadcrumb` errors for a session with no
        // record. `replace_transcript` must propagate that as `Err` so a
        // failed/cancelled turn can surface the lost transcript instead of
        // reporting a clean terminal result. Unlike the old append helper,
        // an empty message list is not a special-cased no-op here: the
        // decision to skip persistence when a turn produced no visible work
        // belongs to the caller, before it builds the full-history payload.
        let failed = AcpServer::replace_transcript(
            Some(Arc::clone(&store)),
            "no-such-session".to_string(),
            vec![ConversationMessage::Chat(ChatMessage::user("hi"))],
            false,
        )
        .await;
        assert!(
            failed.is_err(),
            "a failed store replace must surface as Err, not a silent success"
        );

        let empty = AcpServer::replace_transcript(
            Some(store),
            "no-such-session".to_string(),
            Vec::new(),
            false,
        )
        .await;
        assert!(
            empty.is_err(),
            "an unknown session must still surface Err even with an empty transcript"
        );
    }

    #[tokio::test]
    async fn terminal_persistence_replaces_same_shape_trimmed_history() {
        let cwd = tempfile::tempdir().unwrap();
        let store = Arc::new(AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "same-shape-trim";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        let before = vec![
            ConversationMessage::Chat(ChatMessage::user(
                zeroclaw_runtime::agent::history::HISTORY_TRIM_BREADCRUMB_CANONICAL,
            )),
            ConversationMessage::Chat(ChatMessage::user("old request")),
            ConversationMessage::Chat(ChatMessage::assistant("old answer")),
        ];
        store
            .replace_messages_and_breadcrumb(session_id, &before, true)
            .unwrap();
        // A one-turn cap: the new prompt's turn displaces the old turn whole,
        // leaving the breadcrumb and the new exchange.
        let mut config = make_test_config(cwd.path());
        config
            .runtime_profiles
            .get_mut("default")
            .unwrap()
            .max_history_messages = Some(1);
        let server = Arc::new(AcpServer::new_with_store(
            config,
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));
        server
            .handle_session_load(&serde_json::json!({"sessionId": session_id}))
            .await
            .unwrap();
        let session = server
            .sessions
            .lock()
            .await
            .get(session_id)
            .cloned()
            .unwrap();
        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        session
            .session
            .lock()
            .await
            .agent
            .set_model_provider(Box::new(RecordingNativeProvider { requests }));
        server
            .handle_session_prompt(
                &serde_json::json!({"sessionId": session_id, "prompt": "new request"}),
                &serde_json::json!(1),
            )
            .await
            .unwrap();
        let session = session.session.lock().await;
        assert_eq!(session.agent.history().len(), before.len() + 1);
        assert!(!session.agent.history().iter().any(|message| matches!(
            message, ConversationMessage::Chat(chat) if chat.content == "old request"
        )));
        let stored = store.load_session(session_id).unwrap().unwrap();
        assert!(stored.trim_breadcrumb);
        assert!(!stored.messages.iter().any(|message| matches!(
            message, ConversationMessage::Chat(chat) if chat.content == "old request" || chat.content == "old answer"
        )));
    }

    #[tokio::test]
    async fn terminal_write_retry_preserves_uncommitted_turn_across_identical_prompts() {
        use zeroclaw_runtime::agent::prompt::strip_user_message_timestamp;

        let now = chrono::Local::now();
        let repeat = format!(
            "[CURRENT DATE & TIME: {}]\n\nrepeat",
            now.format("%Y-%m-%d %H:%M:%S %Z")
        );
        for trim_again in [true, false] {
            let cwd = tempfile::tempdir().unwrap();
            let store = Arc::new(AcpSessionStore::new(cwd.path()).unwrap());
            let sid = "retry-terminal-write";
            store
                .create_session(sid, "test-agent", &cwd.path().to_string_lossy(), None)
                .unwrap();
            store
                .append_turn(
                    sid,
                    &[
                        ConversationMessage::Chat(ChatMessage::user("A")),
                        ConversationMessage::Chat(ChatMessage::assistant("old A")),
                        ConversationMessage::Chat(ChatMessage::user(repeat.clone())),
                        ConversationMessage::Chat(ChatMessage::assistant("old B")),
                    ],
                )
                .unwrap();
            let mut config = make_test_config(cwd.path());
            config
                .runtime_profiles
                .get_mut("default")
                .unwrap()
                .max_history_messages = Some(2);
            let server = Arc::new(AcpServer::new_with_store(
                config,
                AcpServerConfig::default(),
                Arc::clone(&store),
            ));
            server
                .handle_session_load(&serde_json::json!({"sessionId": sid}))
                .await
                .unwrap();
            let session = server.sessions.lock().await.get(sid).cloned().unwrap();
            session
                .session
                .lock()
                .await
                .agent
                .set_turn_datetime_for_test(move || now);
            session
                .session
                .lock()
                .await
                .agent
                .set_model_provider(Box::new(RecordingNativeProvider {
                    requests: Arc::default(),
                }));
            let db =
                rusqlite::Connection::open(cwd.path().join("sessions/acp-sessions.db")).unwrap();
            db.execute_batch(
                "CREATE TRIGGER reject_write BEFORE INSERT ON acp_messages
                              BEGIN SELECT RAISE(ABORT, 'transient write failure'); END;",
            )
            .unwrap();
            if trim_again {
                let result = server
                    .handle_session_prompt(
                        &serde_json::json!({"sessionId": sid, "prompt": "repeat"}),
                        &serde_json::json!(1),
                    )
                    .await
                    .unwrap();
                assert_eq!(result["_meta"]["zeroclaw"]["transcriptPersisted"], false);
            } else {
                // Model a deeper compaction that retains only C. Adding D
                // then fits the cap, so only the failed cut requires replacement.
                let mut live = session.session.lock().await;
                let c = vec![
                    ConversationMessage::Chat(ChatMessage::user(repeat.clone())),
                    ConversationMessage::Chat(ChatMessage::assistant("recovered")),
                ];
                live.agent.clear_history();
                live.agent.set_history_has_trim_breadcrumb(true);
                live.agent.seed_conversation_history(
                    std::iter::once(ConversationMessage::Chat(ChatMessage::user(
                        zeroclaw_runtime::agent::history::HISTORY_TRIM_BREADCRUMB_CANONICAL,
                    )))
                    .chain(c.iter().cloned())
                    .collect(),
                );
                AcpServer::persist_terminal_turn(
                    &mut live,
                    Some(Arc::clone(&store)),
                    sid.into(),
                    c,
                    true,
                )
                .await
                .unwrap_err();
            }
            assert_eq!(store.load_session(sid).unwrap().unwrap().messages.len(), 4);
            db.execute_batch("DROP TRIGGER reject_write").unwrap();
            let before = session.session.lock().await.agent.history_trim_generation();
            let result = server
                .handle_session_prompt(
                    &serde_json::json!({"sessionId": sid, "prompt": "D"}),
                    &serde_json::json!(2),
                )
                .await
                .unwrap();
            assert_eq!(result["_meta"]["zeroclaw"]["transcriptPersisted"], true);
            assert_eq!(
                before != session.session.lock().await.agent.history_trim_generation(),
                trim_again
            );
            server
                .handle_session_close(&serde_json::json!({"sessionId": sid}))
                .await
                .unwrap();
            let reopened = AcpSessionStore::new(cwd.path()).unwrap();
            let stored = reopened.load_session(sid).unwrap().unwrap();
            assert!(stored.trim_breadcrumb);
            assert!(
                matches!(&stored.messages[..], [
                _, ConversationMessage::Chat(c), ConversationMessage::Chat(c_answer),
                ConversationMessage::Chat(d), ConversationMessage::Chat(d_answer)
            ] if c.content == repeat && c_answer.content == "recovered" &&
                strip_user_message_timestamp(&d.content) == "D" && d_answer.content == "recovered"),
                "{:?}",
                stored.messages
            );
        }
    }

    async fn assert_failed_write_retry_keeps_protected_opening(
        sid: &str,
        prompt_a: &str,
        prompt_b: &str,
        prompt_c: &str,
        prompt_d: &str,
    ) {
        let cwd = tempfile::tempdir().unwrap();
        let store = Arc::new(AcpSessionStore::new(cwd.path()).unwrap());
        store
            .create_session(sid, "test-agent", &cwd.path().to_string_lossy(), None)
            .unwrap();
        store
            .append_turn(
                sid,
                &[
                    ConversationMessage::Chat(ChatMessage::user(prompt_a)),
                    ConversationMessage::Chat(ChatMessage::assistant("old A")),
                    ConversationMessage::Chat(ChatMessage::user(prompt_b)),
                    ConversationMessage::Chat(ChatMessage::assistant("old B")),
                ],
            )
            .unwrap();
        let config = make_test_config(cwd.path());
        let server = Arc::new(AcpServer::new_with_store(
            config,
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));
        server
            .handle_session_load(&serde_json::json!({"sessionId": sid}))
            .await
            .unwrap();
        let session = server.sessions.lock().await.get(sid).cloned().unwrap();
        let db = rusqlite::Connection::open(cwd.path().join("sessions/acp-sessions.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_write BEFORE INSERT ON acp_messages
                          BEGIN SELECT RAISE(ABORT, 'transient write failure'); END;",
        )
        .unwrap();
        let c = vec![
            ConversationMessage::Chat(ChatMessage::user(prompt_c)),
            ConversationMessage::Chat(ChatMessage::assistant("failed C")),
        ];
        {
            let mut live = session.session.lock().await;
            live.agent.seed_conversation_history(c.clone());
            AcpServer::persist_terminal_turn(
                &mut live,
                Some(Arc::clone(&store)),
                sid.into(),
                c,
                false,
            )
            .await
            .unwrap_err();
        }
        db.execute_batch("DROP TRIGGER reject_write").unwrap();
        let d = vec![
            ConversationMessage::Chat(ChatMessage::user(prompt_d)),
            ConversationMessage::Chat(ChatMessage::assistant("new D")),
        ];
        {
            let mut live = session.session.lock().await;
            // Model protected-opening compaction: A stays, B and C leave, D arrives.
            live.agent.clear_history();
            live.agent.set_history_has_trim_breadcrumb(true);
            live.agent.seed_conversation_history(vec![
                ConversationMessage::Chat(ChatMessage::user(
                    zeroclaw_runtime::agent::history::HISTORY_TRIM_BREADCRUMB_CANONICAL,
                )),
                ConversationMessage::Chat(ChatMessage::user(prompt_a)),
                ConversationMessage::Chat(ChatMessage::assistant("old A")),
                ConversationMessage::Chat(ChatMessage::user(prompt_d)),
                ConversationMessage::Chat(ChatMessage::assistant("new D")),
            ]);
            AcpServer::persist_terminal_turn(
                &mut live,
                Some(Arc::clone(&store)),
                sid.into(),
                d,
                true,
            )
            .await
            .unwrap();
        }
        server
            .handle_session_close(&serde_json::json!({"sessionId": sid}))
            .await
            .unwrap();
        let reopened = AcpSessionStore::new(cwd.path()).unwrap();
        let stored = reopened.load_session(sid).unwrap().unwrap();
        assert!(stored.trim_breadcrumb);
        assert!(
            matches!(&stored.messages[..], [
                _,
                ConversationMessage::Chat(a),
                ConversationMessage::Chat(a_answer),
                ConversationMessage::Chat(d_prompt),
                ConversationMessage::Chat(d_answer)
            ] if a.content == prompt_a
                && a_answer.content == "old A"
                && d_prompt.content == prompt_d
                && d_answer.content == "new D"),
            "{:?}",
            stored.messages
        );
        assert!(
            !stored.messages.iter().any(|message| matches!(
                message,
                ConversationMessage::Chat(chat)
                    if chat.content == "old B" || chat.content == "failed C"
            )),
            "{:?}",
            stored.messages
        );
        if prompt_a != prompt_b {
            assert!(
                !stored.messages.iter().any(|message| matches!(
                    message,
                    ConversationMessage::Chat(chat)
                        if chat.content == prompt_b || chat.content == prompt_c
                )),
                "{:?}",
                stored.messages
            );
        }
    }

    #[tokio::test]
    async fn failed_write_retry_keeps_protected_opening_after_middle_compaction() {
        assert_failed_write_retry_keeps_protected_opening(
            "retry-middle-compaction",
            "A",
            "B",
            "C",
            "D",
        )
        .await;
    }

    #[tokio::test]
    async fn failed_write_retry_keeps_protected_opening_when_prompts_repeat() {
        assert_failed_write_retry_keeps_protected_opening(
            "retry-middle-compaction-repeat",
            "same",
            "same",
            "same",
            "same",
        )
        .await;
    }

    fn same_second_status_turn(
        prompt: &str,
        call_id: &str,
        result: &str,
    ) -> Vec<ConversationMessage> {
        use zeroclaw_api::model_provider::ToolResultMessage;

        vec![
            ConversationMessage::Chat(ChatMessage::user(prompt)),
            ConversationMessage::AssistantToolCalls {
                text: None,
                tool_calls: vec![ToolCall {
                    id: call_id.to_string(),
                    name: "shell".to_string(),
                    arguments: "{}".to_string(),
                    extra_content: None,
                }],
                reasoning_content: None,
            },
            ConversationMessage::ToolResults(vec![ToolResultMessage {
                session_prompt_tool_result: false,
                tool_call_id: call_id.to_string(),
                content: result.to_string(),
                tool_name: "shell".to_string(),
            }]),
            ConversationMessage::Chat(ChatMessage::assistant("OK")),
        ]
    }

    fn stored_tool_ids(messages: &[ConversationMessage]) -> Vec<String> {
        messages
            .iter()
            .flat_map(|message| match message {
                ConversationMessage::AssistantToolCalls { tool_calls, .. } => tool_calls
                    .iter()
                    .map(|call| call.id.clone())
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect()
    }

    async fn assert_trim_keeps_surviving_same_second_status_turn(sid: &str, keep_opening: bool) {
        let cwd = tempfile::tempdir().unwrap();
        let store = Arc::new(AcpSessionStore::new(cwd.path()).unwrap());
        store
            .create_session(sid, "test-agent", &cwd.path().to_string_lossy(), None)
            .unwrap();
        let prompt = "[CURRENT DATE & TIME: 2027-01-01 12:00:00 UTC]\n\nstatus";
        let opening = [
            ConversationMessage::Chat(ChatMessage::user("opening")),
            ConversationMessage::Chat(ChatMessage::assistant("opened")),
        ];
        let old_turn = same_second_status_turn(prompt, "old-call", "old-result");
        let new_turn = same_second_status_turn(prompt, "new-call", "new-result");
        let mut stored = Vec::new();
        if keep_opening {
            stored.extend(opening.iter().cloned());
        }
        stored.extend(old_turn.iter().cloned());
        store.append_turn(sid, &stored).unwrap();

        let config = make_test_config(cwd.path());
        let server = Arc::new(AcpServer::new_with_store(
            config,
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));
        server
            .handle_session_load(&serde_json::json!({"sessionId": sid}))
            .await
            .unwrap();
        let session = server.sessions.lock().await.get(sid).cloned().unwrap();
        {
            let mut live = session.session.lock().await;
            live.agent.clear_history();
            live.agent.set_history_has_trim_breadcrumb(true);
            let mut retained = vec![ConversationMessage::Chat(ChatMessage::user(
                zeroclaw_runtime::agent::history::HISTORY_TRIM_BREADCRUMB_CANONICAL,
            ))];
            if keep_opening {
                retained.extend(opening.iter().cloned());
            }
            retained.extend(new_turn.iter().cloned());
            live.agent.seed_conversation_history(retained);
            AcpServer::persist_terminal_turn(
                &mut live,
                Some(Arc::clone(&store)),
                sid.into(),
                new_turn,
                true,
            )
            .await
            .unwrap();
        }
        server
            .handle_session_close(&serde_json::json!({"sessionId": sid}))
            .await
            .unwrap();
        let reopened = AcpSessionStore::new(cwd.path()).unwrap();
        let stored = reopened.load_session(sid).unwrap().unwrap();
        assert_eq!(
            stored_tool_ids(&stored.messages),
            ["new-call"],
            "{:?}",
            stored.messages
        );
        assert!(
            stored.messages.iter().any(|message| matches!(
                message,
                ConversationMessage::ToolResults(results)
                    if results.iter().any(|result| result.content == "new-result")
            )),
            "{:?}",
            stored.messages
        );
        assert!(
            !stored.messages.iter().any(|message| matches!(
                message,
                ConversationMessage::ToolResults(results)
                    if results.iter().any(|result| result.content == "old-result")
            )),
            "{:?}",
            stored.messages
        );
        if keep_opening {
            assert!(
                stored.messages.iter().any(|message| matches!(
                    message,
                    ConversationMessage::Chat(chat) if chat.content == "opening"
                )),
                "{:?}",
                stored.messages
            );
        }
    }

    #[tokio::test]
    async fn one_turn_trim_keeps_surviving_same_second_status_tool_result() {
        assert_trim_keeps_surviving_same_second_status_turn("same-second-status-trim", false).await;
    }

    #[tokio::test]
    async fn protected_opening_trim_keeps_surviving_same_second_status_tool_result() {
        assert_trim_keeps_surviving_same_second_status_turn(
            "same-second-status-protected-opening",
            true,
        )
        .await;
    }

    fn same_second_direct_status_turn(prompt: &str) -> Vec<ConversationMessage> {
        vec![
            ConversationMessage::Chat(ChatMessage::user(prompt)),
            ConversationMessage::Chat(ChatMessage::assistant("OK")),
        ]
    }

    async fn assert_trim_keeps_surviving_same_second_direct_answer(sid: &str, keep_opening: bool) {
        let cwd = tempfile::tempdir().unwrap();
        let store = Arc::new(AcpSessionStore::new(cwd.path()).unwrap());
        store
            .create_session(sid, "test-agent", &cwd.path().to_string_lossy(), None)
            .unwrap();
        let prompt = "[CURRENT DATE & TIME: 2027-01-01 12:00:00 UTC]\n\nstatus";
        let opening = [
            ConversationMessage::Chat(ChatMessage::user("opening")),
            ConversationMessage::Chat(ChatMessage::assistant("opened")),
        ];
        let old_turn = same_second_status_turn(prompt, "old-call", "old-result");
        let new_turn = same_second_direct_status_turn(prompt);
        let mut stored = Vec::new();
        if keep_opening {
            stored.extend(opening.iter().cloned());
        }
        stored.extend(old_turn.iter().cloned());
        store.append_turn(sid, &stored).unwrap();

        let config = make_test_config(cwd.path());
        let server = Arc::new(AcpServer::new_with_store(
            config,
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));
        server
            .handle_session_load(&serde_json::json!({"sessionId": sid}))
            .await
            .unwrap();
        let session = server.sessions.lock().await.get(sid).cloned().unwrap();
        {
            let mut live = session.session.lock().await;
            live.agent.clear_history();
            live.agent.set_history_has_trim_breadcrumb(true);
            let mut retained = vec![ConversationMessage::Chat(ChatMessage::user(
                zeroclaw_runtime::agent::history::HISTORY_TRIM_BREADCRUMB_CANONICAL,
            ))];
            if keep_opening {
                retained.extend(opening.iter().cloned());
            }
            retained.extend(new_turn.iter().cloned());
            live.agent.seed_conversation_history(retained);
            AcpServer::persist_terminal_turn(
                &mut live,
                Some(Arc::clone(&store)),
                sid.into(),
                new_turn,
                true,
            )
            .await
            .unwrap();
        }
        server
            .handle_session_close(&serde_json::json!({"sessionId": sid}))
            .await
            .unwrap();
        let reopened = AcpSessionStore::new(cwd.path()).unwrap();
        let stored = reopened.load_session(sid).unwrap().unwrap();
        assert!(
            stored_tool_ids(&stored.messages).is_empty(),
            "{:?}",
            stored.messages
        );
        assert!(
            !stored.messages.iter().any(|message| matches!(
                message,
                ConversationMessage::ToolResults(results)
                    if results.iter().any(|result| result.content == "old-result")
            )),
            "{:?}",
            stored.messages
        );
        assert!(
            stored.messages.iter().any(|message| matches!(
                message,
                ConversationMessage::Chat(chat) if chat.role == "assistant" && chat.content == "OK"
            )),
            "{:?}",
            stored.messages
        );
        if keep_opening {
            assert!(
                stored.messages.iter().any(|message| matches!(
                    message,
                    ConversationMessage::Chat(chat) if chat.content == "opening"
                )),
                "{:?}",
                stored.messages
            );
        }
    }

    #[tokio::test]
    async fn one_turn_trim_keeps_surviving_same_second_direct_answer() {
        assert_trim_keeps_surviving_same_second_direct_answer("same-second-direct-trim", false)
            .await;
    }

    #[tokio::test]
    async fn protected_opening_trim_keeps_surviving_same_second_direct_answer() {
        assert_trim_keeps_surviving_same_second_direct_answer(
            "same-second-direct-protected-opening",
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn live_trim_after_restore_keeps_original_terminal_rows_on_reopen() {
        let cwd = tempfile::tempdir().unwrap();
        let store = Arc::new(AcpSessionStore::new(cwd.path()).unwrap());
        let sid = "live-terminal-trim";
        store
            .create_session(sid, "test-agent", &cwd.path().to_string_lossy(), None)
            .unwrap();
        let rejected = "failed [IMAGE:/tmp/rejected.png]";
        store
            .append_turn(
                sid,
                &[
                    ConversationMessage::Chat(ChatMessage::user("evicted")),
                    ConversationMessage::Chat(ChatMessage::assistant("old answer")),
                    ConversationMessage::Chat(ChatMessage::user(rejected)),
                    AcpTurnBoundary::Failed.message(),
                    ConversationMessage::Chat(ChatMessage::user("cancelled")),
                    AcpTurnBoundary::Cancelled.message(),
                ],
            )
            .unwrap();
        let mut config = make_test_config(cwd.path());
        config
            .runtime_profiles
            .get_mut("default")
            .unwrap()
            .max_history_messages = Some(3);
        let server = Arc::new(AcpServer::new_with_store(
            config,
            AcpServerConfig::default(),
            store,
        ));
        server
            .handle_session_load(&serde_json::json!({"sessionId": sid}))
            .await
            .unwrap();
        let session = server.sessions.lock().await.get(sid).cloned().unwrap();
        session
            .session
            .lock()
            .await
            .agent
            .set_model_provider(Box::new(RecordingNativeProvider {
                requests: Arc::default(),
            }));
        let response = server
            .handle_session_prompt(
                &serde_json::json!({"sessionId": sid, "prompt": "follow up"}),
                &serde_json::json!(1),
            )
            .await
            .unwrap();
        assert_eq!(response["_meta"]["zeroclaw"]["transcriptPersisted"], true);
        server
            .handle_session_close(&serde_json::json!({"sessionId": sid}))
            .await
            .unwrap();
        let reopened = AcpSessionStore::new(cwd.path()).unwrap();
        let messages = reopened.load_session(sid).unwrap().unwrap().messages;
        assert_eq!(
            messages
                .iter()
                .filter_map(AcpTurnBoundary::from_message)
                .collect::<Vec<_>>(),
            [AcpTurnBoundary::Failed, AcpTurnBoundary::Cancelled]
        );
        assert!(
            messages
                .iter()
                .any(|m| matches!(m, ConversationMessage::Chat(chat) if chat.content == rejected))
        );
        assert!(
            !messages
                .iter()
                .any(|m| matches!(m, ConversationMessage::Chat(chat) if chat.content == "evicted"))
        );
    }

    #[tokio::test]
    async fn session_load_persists_a_restore_time_trim_before_going_live() {
        // An over-cap restored transcript trims in memory as soon as it is
        // seeded (`seed_conversation_history_with_event`), before the
        // session ever goes live. That retained projection and its
        // corrected breadcrumb must already be durable at that point: if the
        // process restarts or the client closes the session without another
        // prompt, the next `session/load` must see the already-capped
        // transcript, not the untrimmed rows that produced it.
        let cwd = tempfile::tempdir().unwrap();
        let store = Arc::new(AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "session-load-restore-trim";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        let over_cap = vec![
            ConversationMessage::Chat(ChatMessage::user("turn one request")),
            ConversationMessage::Chat(ChatMessage::assistant("turn one answer")),
            ConversationMessage::Chat(ChatMessage::user("turn two request")),
            AcpTurnBoundary::Cancelled.message(),
            ConversationMessage::Chat(ChatMessage::user("turn three request")),
            AcpTurnBoundary::Failed.message(),
        ];
        store
            .replace_messages_and_breadcrumb(session_id, &over_cap, false)
            .unwrap();

        let mut config = make_test_config(cwd.path());
        config
            .runtime_profiles
            .get_mut("default")
            .unwrap()
            .max_history_messages = Some(2);
        let server = Arc::new(AcpServer::new_with_store(
            config,
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));

        server
            .handle_session_load(&serde_json::json!({"sessionId": session_id}))
            .await
            .expect("session/load must succeed");

        // No further prompt is issued: the durable record must already
        // reflect the restore-time trim.
        let stored = store
            .load_session(session_id)
            .unwrap()
            .expect("session record must still exist");
        assert_eq!(
            stored
                .messages
                .iter()
                .filter_map(AcpTurnBoundary::from_message)
                .collect::<Vec<_>>(),
            [AcpTurnBoundary::Cancelled, AcpTurnBoundary::Failed]
        );
        assert!(
            stored.trim_breadcrumb,
            "restore-time trim must persist the corrected breadcrumb"
        );
        assert!(
            stored.messages.len() < over_cap.len(),
            "restore-time trim must persist the retained (capped) transcript, not the \
             untrimmed rows it was seeded from: {:?}",
            stored.messages
        );
        assert!(
            !stored.messages.iter().any(|message| matches!(
                message, ConversationMessage::Chat(chat) if chat.content == "turn one request"
            )),
            "the oldest trimmed turn must not survive in the durable store: {:?}",
            stored.messages
        );
    }

    /// `(content, created_at)` of a session's `acp_messages` rows in id order,
    /// read straight from the database file: no store reader exposes the time.
    fn acp_message_times(workspace: &std::path::Path, session_uuid: &str) -> Vec<(String, String)> {
        let conn =
            rusqlite::Connection::open(workspace.join("sessions").join("acp-sessions.db")).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT m.content, m.created_at
                   FROM acp_messages m JOIN acp_sessions s ON s.id = m.session_id
                  WHERE s.session_uuid = ?1 ORDER BY m.id",
            )
            .unwrap();
        stmt.query_map([session_uuid], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[tokio::test]
    async fn session_load_restore_trim_keeps_created_at_of_the_retained_rows() {
        let cwd = tempfile::tempdir().unwrap();
        let store = Arc::new(AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "session-load-restore-trim-times";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        let over_cap = vec![
            ConversationMessage::Chat(ChatMessage::user("turn one request")),
            ConversationMessage::Chat(ChatMessage::assistant("turn one answer")),
            ConversationMessage::Chat(ChatMessage::user("turn two request")),
            ConversationMessage::Chat(ChatMessage::assistant("turn two answer")),
            ConversationMessage::Chat(ChatMessage::user("turn three request")),
            ConversationMessage::Chat(ChatMessage::assistant("turn three answer")),
        ];
        store
            .replace_messages_and_breadcrumb(session_id, &over_cap, false)
            .unwrap();
        let before = acp_message_times(cwd.path(), session_id);
        assert_eq!(before.len(), 6);

        let mut config = make_test_config(cwd.path());
        config
            .runtime_profiles
            .get_mut("default")
            .unwrap()
            .max_history_messages = Some(2);
        let server = Arc::new(AcpServer::new_with_store(
            config,
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        server
            .handle_session_load(&serde_json::json!({"sessionId": session_id}))
            .await
            .expect("session/load must succeed");

        let after = acp_message_times(cwd.path(), session_id);
        let time_of = |rows: &[(String, String)], text: &str| {
            rows.iter()
                .find(|(content, _)| content == text)
                .map(|(_, created_at)| created_at.clone())
        };
        for text in [
            "turn two request",
            "turn two answer",
            "turn three request",
            "turn three answer",
        ] {
            assert!(
                time_of(&after, text).is_some(),
                "{text} must survive the trim: {after:?}"
            );
            assert_eq!(
                time_of(&after, text),
                time_of(&before, text),
                "{text} keeps the time it was first persisted"
            );
        }
        assert!(
            time_of(&after, "turn one request").is_none(),
            "the trimmed turn is gone: {after:?}"
        );
        // The breadcrumb row is new: stamped when the trim happened.
        assert_eq!(
            after.len(),
            5,
            "breadcrumb plus two retained turns: {after:?}"
        );
        assert!(
            !after[0].0.starts_with("turn "),
            "the first row is the breadcrumb: {after:?}"
        );
        assert!(
            after[0].1 > before[5].1,
            "the breadcrumb is stamped after every row that already existed: {after:?}"
        );
    }

    #[tokio::test]
    async fn session_resume_persists_a_restore_time_trim_before_going_live() {
        // Same contract as `session_load_persists_a_restore_time_trim_before_going_live`
        // but for `session/resume`, which seeds the agent's history the same
        // way `session/load` does.
        let cwd = tempfile::tempdir().unwrap();
        let store = Arc::new(AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "session-resume-restore-trim";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        let over_cap = vec![
            ConversationMessage::Chat(ChatMessage::user("turn one request")),
            ConversationMessage::Chat(ChatMessage::assistant("turn one answer")),
            ConversationMessage::Chat(ChatMessage::user("turn two request")),
            AcpTurnBoundary::Cancelled.message(),
            ConversationMessage::Chat(ChatMessage::user("turn three request")),
            AcpTurnBoundary::Failed.message(),
        ];
        store
            .replace_messages_and_breadcrumb(session_id, &over_cap, false)
            .unwrap();

        let mut config = make_test_config(cwd.path());
        config
            .runtime_profiles
            .get_mut("default")
            .unwrap()
            .max_history_messages = Some(2);
        let server = Arc::new(AcpServer::new_with_store(
            config,
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));

        server
            .handle_session_resume(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/resume must succeed");

        // No further prompt is issued: the durable record must already
        // reflect the restore-time trim.
        let stored = store
            .load_session(session_id)
            .unwrap()
            .expect("session record must still exist");
        assert_eq!(
            stored
                .messages
                .iter()
                .filter_map(AcpTurnBoundary::from_message)
                .collect::<Vec<_>>(),
            [AcpTurnBoundary::Cancelled, AcpTurnBoundary::Failed]
        );
        assert!(
            stored.trim_breadcrumb,
            "restore-time trim must persist the corrected breadcrumb"
        );
        assert!(
            stored.messages.len() < over_cap.len(),
            "restore-time trim must persist the retained (capped) transcript, not the \
             untrimmed rows it was seeded from: {:?}",
            stored.messages
        );
        assert!(
            !stored.messages.iter().any(|message| matches!(
                message, ConversationMessage::Chat(chat) if chat.content == "turn one request"
            )),
            "the oldest trimmed turn must not survive in the durable store: {:?}",
            stored.messages
        );
    }

    #[tokio::test]
    async fn replace_transcript_does_not_resurrect_a_turn_the_agent_already_trimmed() {
        use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage};

        // Simulate a prior terminal write that persisted an older turn, then a
        // later terminal write for a turn during which the live agent had
        // already dropped that older turn via history-trim. The durable
        // transcript must end up matching the agent's authoritative
        // post-trim history, not the union of both writes: a delta-append
        // here would leave the discarded turn in the store for the next
        // `session/load` to resurrect.
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-replace-not-append";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();

        let old_turn = vec![
            ConversationMessage::Chat(ChatMessage::user("old request")),
            ConversationMessage::Chat(ChatMessage::assistant("old answer")),
        ];
        AcpServer::replace_transcript(
            Some(Arc::clone(&store)),
            session_id.to_string(),
            old_turn,
            false,
        )
        .await
        .expect("first terminal write must persist");

        // The live agent trimmed the old turn before this next terminal write,
        // so its authoritative history contains only the new turn plus the
        // trim breadcrumb, never the old rows.
        let post_trim_history = vec![
            ConversationMessage::Chat(ChatMessage::assistant(
                "[earlier conversation history was trimmed]",
            )),
            ConversationMessage::Chat(ChatMessage::user("new request")),
            ConversationMessage::Chat(ChatMessage::assistant("new answer")),
        ];
        AcpServer::replace_transcript(
            Some(Arc::clone(&store)),
            session_id.to_string(),
            post_trim_history,
            true,
        )
        .await
        .expect("second terminal write must persist the authoritative post-trim history");

        let data = store
            .load_session(session_id)
            .unwrap()
            .expect("session record must exist");

        assert!(
            !data
                .messages
                .iter()
                .any(|m| matches!(m, ConversationMessage::Chat(chat) if chat.content.contains("old request") || chat.content.contains("old answer"))),
            "the discarded turn must not survive as stale durable rows: {:?}",
            data.messages
        );
        assert!(
            data.messages
                .iter()
                .any(|m| matches!(m, ConversationMessage::Chat(chat) if chat.content.contains("new request"))),
            "the retained turn must be present: {:?}",
            data.messages
        );
        assert!(
            data.trim_breadcrumb,
            "the breadcrumb flag must be persisted together with the trimmed transcript"
        );
    }

    #[tokio::test]
    async fn cancel_then_next_prompt_does_not_resend_interruption_marker() {
        use std::sync::Arc as StdArc;

        use tokio::sync::Notify;
        use zeroclaw_api::model_provider::ChatMessage;

        // A provider that parks inside `chat` so the first turn is in flight and
        // can be cancelled mid-turn.
        struct BarrierProvider {
            entered: StdArc<Notify>,
            release: StdArc<Notify>,
        }
        impl zeroclaw_api::attribution::Attributable for BarrierProvider {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Provider(
                    zeroclaw_api::attribution::ProviderKind::Model(
                        zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "BarrierProvider"
            }
        }
        #[async_trait]
        impl zeroclaw_api::model_provider::ModelProvider for BarrierProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                Ok("done".to_string())
            }
            async fn chat(
                &self,
                _request: zeroclaw_api::model_provider::ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<zeroclaw_api::model_provider::ChatResponse> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(zeroclaw_api::model_provider::ChatResponse {
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                })
            }
        }

        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let server = Arc::new(AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));
        let session_id = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        let entered = StdArc::new(Notify::new());
        let release = StdArc::new(Notify::new());
        {
            let session = server
                .sessions
                .lock()
                .await
                .get(&session_id)
                .cloned()
                .expect("new session must be active");
            session
                .session
                .lock()
                .await
                .agent
                .set_model_provider(Box::new(BarrierProvider {
                    entered: StdArc::clone(&entered),
                    release: StdArc::clone(&release),
                }));
        }

        // First turn: park it in the provider, then cancel it mid-turn.
        let prompt_server = Arc::clone(&server);
        let prompt_sid = session_id.clone();
        let prompt = zeroclaw_spawn::spawn!(async move {
            prompt_server
                .handle_session_prompt(
                    &serde_json::json!({ "sessionId": prompt_sid, "prompt": "first prompt" }),
                    &serde_json::json!(1),
                )
                .await
        });
        entered.notified().await;
        server
            .handle_session_cancel(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect("cancel resolves");
        release.notify_one();
        prompt
            .await
            .unwrap()
            .expect("a cancelled turn is a terminal outcome, not an error");

        // Swap in a provider that records the request it receives.
        let requests: Arc<parking_lot::Mutex<Vec<Vec<ChatMessage>>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        {
            let session = server
                .sessions
                .lock()
                .await
                .get(&session_id)
                .cloned()
                .expect("session must still be active after cancel");
            session
                .session
                .lock()
                .await
                .agent
                .set_model_provider(Box::new(RecordingNativeProvider {
                    requests: Arc::clone(&requests),
                }));
        }

        // Second turn on the SAME active session must not resend the generic
        // interruption marker to the provider.
        server
            .handle_session_prompt(
                &serde_json::json!({ "sessionId": session_id, "prompt": "second prompt" }),
                &serde_json::json!(2),
            )
            .await
            .expect("the next prompt must reach the provider");

        let marker = zeroclaw_runtime::i18n::get_required_cli_string("turn-interrupted-by-user");
        let requests = requests.lock();
        assert_eq!(requests.len(), 1, "expected exactly one provider request");
        assert!(
            !requests[0].iter().any(|m| m.content == marker),
            "the interruption marker must not be re-sent to the next provider: {:?}",
            requests[0]
        );
        assert!(
            requests[0]
                .iter()
                .any(|m| m.role == "user" && m.content.contains("first prompt")),
            "the earlier user prompt should still be present (only the marker is stripped): {:?}",
            requests[0]
        );
    }

    #[tokio::test]
    async fn resumed_session_sanitizes_incomplete_call_and_cancellation_sentinel() {
        use zeroclaw_api::model_provider::{ConversationMessage, ToolCall};

        // `session/resume` seeds provider history without client replay, so it
        // must apply the same typed restore sanitization as `session/load`: an
        // incomplete native call and a cancellation sentinel restored here must
        // not reach the next provider request.
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-resume-sanitize";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        // A failed turn left an unmatched native call...
        store
            .append_turn(
                session_id,
                &AcpServer::failed_turn_transcript(vec![
                    ConversationMessage::Chat(ChatMessage::user("inspect the workspace")),
                    ConversationMessage::AssistantToolCalls {
                        text: None,
                        tool_calls: vec![ToolCall {
                            id: "toolu_incomplete".to_string(),
                            name: "shell".to_string(),
                            arguments: "{}".to_string(),
                            extra_content: None,
                        }],
                        reasoning_content: None,
                    },
                ]),
            )
            .unwrap();
        // ...and a later turn was client-cancelled (structured sentinel stored).
        let interrupted =
            zeroclaw_runtime::i18n::get_required_cli_string("turn-interrupted-by-user");
        store
            .append_turn(
                session_id,
                &AcpServer::cancelled_turn_transcript(vec![ConversationMessage::Chat(
                    ChatMessage::user("do a thing"),
                )]),
            )
            .unwrap();

        let server = Arc::new(AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));
        server
            .handle_session_resume(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/resume must succeed");

        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let session = server
            .sessions
            .lock()
            .await
            .get(session_id)
            .cloned()
            .expect("resumed session must be active");
        session
            .session
            .lock()
            .await
            .agent
            .set_model_provider(Box::new(RecordingNativeProvider {
                requests: Arc::clone(&requests),
            }));

        server
            .handle_session_prompt(
                &serde_json::json!({ "sessionId": session_id, "prompt": "continue" }),
                &serde_json::json!(2),
            )
            .await
            .expect("the next prompt must reach the provider");

        let requests = requests.lock();
        assert_eq!(requests.len(), 1, "expected exactly one provider request");
        for message in &requests[0] {
            assert!(
                !message.content.contains("toolu_incomplete")
                    && !message.content.contains(&interrupted)
                    && !message.content.contains("turn-cancelled"),
                "resumed provider history leaked an unmatched call / cancellation: {message:?}"
            );
        }
    }

    #[tokio::test]
    async fn session_load_replays_incomplete_call_but_seeds_repaired_history() {
        use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage, ToolCall};

        // The two projections are split: the failed turn's visible activity must
        // survive reload for the client, while only provider-facing history
        // drops the unsafe partial exchange. Repairing the replay source too
        // would delete the tool call the user already saw.
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-replay-vs-seed";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        store
            .append_turn(
                session_id,
                &AcpServer::failed_turn_transcript(vec![
                    ConversationMessage::Chat(ChatMessage::user("inspect the workspace")),
                    ConversationMessage::AssistantToolCalls {
                        text: None,
                        tool_calls: vec![ToolCall {
                            id: "toolu_incomplete".to_string(),
                            name: "shell".to_string(),
                            arguments: "{}".to_string(),
                            extra_content: None,
                        }],
                        reasoning_content: None,
                    },
                ]),
            )
            .unwrap();

        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));
        server
            .handle_session_load(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/load must succeed");

        let mut notifications = Vec::new();
        while let Ok(msg) = writer_rx.try_recv() {
            notifications.push(msg);
        }
        assert!(
            notifications.iter().any(|n| n.contains("toolu_incomplete")),
            "the client must still see the tool call the failed turn produced: {notifications:?}"
        );

        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let session = server
            .sessions
            .lock()
            .await
            .get(session_id)
            .cloned()
            .expect("loaded session must be active");
        session
            .session
            .lock()
            .await
            .agent
            .set_model_provider(Box::new(RecordingNativeProvider {
                requests: Arc::clone(&requests),
            }));
        server
            .handle_session_prompt(
                &serde_json::json!({ "sessionId": session_id, "prompt": "continue" }),
                &serde_json::json!(2),
            )
            .await
            .expect("the next prompt must reach the provider");

        let requests = requests.lock();
        assert_eq!(requests.len(), 1, "expected exactly one provider request");
        for message in &requests[0] {
            assert!(
                !message.content.contains("toolu_incomplete"),
                "the provider seed must not carry the unmatched call: {message:?}"
            );
        }
    }

    #[tokio::test]
    async fn session_load_replays_rejected_image_but_keeps_it_out_of_the_seed() {
        use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage};

        // A turn whose image the provider rejected is now durable. If the seed
        // keeps the marker, a vision-capable provider re-attaches that same
        // image to every later prompt and the session stays broken.
        let cwd = tempfile::tempdir().unwrap();
        let image_path = cwd.path().join("rejected.png");
        std::fs::write(&image_path, b"not really a png").unwrap();
        let marker = format!("look at this [IMAGE:{}]", image_path.display());

        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-rejected-image";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        store
            .append_turn(
                session_id,
                &AcpServer::failed_turn_transcript(vec![ConversationMessage::Chat(
                    ChatMessage::user(marker.clone()),
                )]),
            )
            .unwrap();

        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));
        server
            .handle_session_load(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/load must succeed");

        let mut notifications = Vec::new();
        while let Ok(msg) = writer_rx.try_recv() {
            notifications.push(msg);
        }
        assert!(
            notifications.iter().any(|n| n.contains("rejected.png")),
            "the client must still replay the attachment the user sent: {notifications:?}"
        );

        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let session = server
            .sessions
            .lock()
            .await
            .get(session_id)
            .cloned()
            .expect("loaded session must be active");
        session
            .session
            .lock()
            .await
            .agent
            .set_model_provider(Box::new(RecordingNativeProvider {
                requests: Arc::clone(&requests),
            }));
        server
            .handle_session_prompt(
                &serde_json::json!({ "sessionId": session_id, "prompt": "just text now" }),
                &serde_json::json!(2),
            )
            .await
            .expect("the next prompt must reach the provider");

        let requests = requests.lock();
        assert_eq!(requests.len(), 1, "expected exactly one provider request");
        for message in &requests[0] {
            assert!(
                !message.content.contains("rejected.png"),
                "the rejected attachment must not be resent: {message:?}"
            );
        }
        let omitted =
            zeroclaw_runtime::i18n::get_required_cli_string("turn-failed-attachment-omitted");
        assert!(
            requests[0]
                .iter()
                .any(|message| message.content.contains(&omitted)),
            "the seed should say an attachment was dropped, not silently lose it: {:?}",
            requests[0]
        );
    }

    #[tokio::test]
    async fn restored_failed_turn_is_recognized_across_locales() {
        use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage};

        // A failed image turn is persisted through the production boundary and
        // reloaded by a process that did not render its marker. Durable
        // identity is the terminal role, independent of the localized `[turn failed]`
        // text, so recognition cannot depend on the locale: the provider seed
        // omits the rejected attachment while the client replay keeps the
        // attachment and renders the marker localized at projection time.
        let cwd = tempfile::tempdir().unwrap();
        let image_path = cwd.path().join("cross-locale.png");
        std::fs::write(&image_path, valid_1x1_png()).unwrap();
        let marker = format!("look at this [IMAGE:{}]", image_path.display());

        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-cross-locale-failed-turn";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        let accepted = cwd.path().join("accepted.png");
        std::fs::write(&accepted, valid_1x1_png()).unwrap();
        store
            .append_turn(
                session_id,
                &[
                    ConversationMessage::Chat(ChatMessage::user(format!(
                        "accepted [IMAGE:{}]",
                        accepted.display()
                    ))),
                    ConversationMessage::Chat(ChatMessage::assistant(FAILURE_TURN_SENTINEL)),
                ],
            )
            .unwrap();
        store
            .append_turn(
                session_id,
                &AcpServer::failed_turn_transcript(vec![ConversationMessage::Chat(
                    ChatMessage::user(marker.clone()),
                )]),
            )
            .unwrap();

        drop(store);
        let store = Arc::new(AcpSessionStore::new(cwd.path()).unwrap());
        let stored = store.load_session(session_id).unwrap().unwrap();
        assert_eq!(
            stored
                .messages
                .last()
                .and_then(AcpTurnBoundary::from_message),
            Some(AcpTurnBoundary::Failed)
        );

        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));
        server
            .handle_session_load(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/load must succeed");

        let mut notifications = Vec::new();
        while let Ok(msg) = writer_rx.try_recv() {
            notifications.push(msg);
        }
        let localized = zeroclaw_runtime::i18n::get_required_cli_string("turn-failed");
        assert!(
            notifications.iter().any(|n| n.contains("cross-locale.png")),
            "the client must still replay the attachment the user sent: {notifications:?}"
        );
        assert!(
            notifications.iter().any(|n| n.contains(&localized)),
            "the client must see the failure marker localized at projection time: {notifications:?}"
        );
        assert_eq!(
            notifications
                .iter()
                .filter(|n| n.contains(FAILURE_TURN_SENTINEL))
                .count(),
            1,
            "only the model-authored literal should reach the client"
        );

        // Vision-capable: historical image markers are retained, not stripped,
        // so the only way the request stays clean is the seed degradation.
        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let session = server
            .sessions
            .lock()
            .await
            .get(session_id)
            .cloned()
            .expect("loaded session must be active");
        session
            .session
            .lock()
            .await
            .agent
            .set_model_provider(Box::new(RecordingVisionProvider {
                requests: Arc::clone(&requests),
            }));
        server
            .handle_session_prompt(
                &serde_json::json!({ "sessionId": session_id, "prompt": "just text now" }),
                &serde_json::json!(2),
            )
            .await
            .expect("the next prompt must reach the provider");

        let requests = requests.lock();
        assert_eq!(requests.len(), 1, "expected exactly one provider request");
        assert!(
            requests[0]
                .iter()
                .any(|m| m.role == "assistant" && m.content == FAILURE_TURN_SENTINEL)
        );
        assert!(
            requests[0]
                .iter()
                .any(|m| m.content.contains("accepted") && m.content.contains("data:image")),
            "a successful answer that matches the old sentinel must keep its image"
        );
        assert!(
            !requests[0]
                .iter()
                .any(|m| m.content.contains("look at this") && m.content.contains("data:image"))
        );
        let omitted =
            zeroclaw_runtime::i18n::get_required_cli_string("turn-failed-attachment-omitted");
        assert!(
            requests[0]
                .iter()
                .any(|message| message.content.contains(&omitted)),
            "the seed should say an attachment was dropped: {:?}",
            requests[0]
        );
    }

    #[tokio::test]
    async fn failed_image_turn_degrades_media_on_the_active_session() {
        use std::sync::Arc as StdArc;

        use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage};

        // The restore path is not the only poisoned path. The failed turn is
        // also the trailing span of the LIVE agent history, and a
        // vision-capable provider retains historical image markers: without a
        // live correction the same rejected attachment is re-attached to the
        // very next prompt of the same still-active session. The first
        // provider call rejects the image (non-retryable); the second prompt
        // must go out without it while the durable transcript keeps it.
        struct RejectingVisionProvider {
            requests: Arc<parking_lot::Mutex<Vec<Vec<ChatMessage>>>>,
            first_call_done: StdArc<std::sync::atomic::AtomicBool>,
        }

        impl zeroclaw_api::attribution::Attributable for RejectingVisionProvider {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Provider(
                    zeroclaw_api::attribution::ProviderKind::Model(
                        zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }

            fn alias(&self) -> &str {
                "RejectingVisionProvider"
            }
        }

        #[async_trait]
        impl ModelProvider for RejectingVisionProvider {
            fn capabilities(&self) -> zeroclaw_api::model_provider::ProviderCapabilities {
                zeroclaw_api::model_provider::ProviderCapabilities {
                    native_tool_calling: true,
                    vision: true,
                    ..Default::default()
                }
            }

            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("provider rejected the request")
            }

            async fn chat(
                &self,
                request: zeroclaw_api::model_provider::ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<zeroclaw_api::model_provider::ChatResponse> {
                self.requests.lock().push(request.messages.to_vec());
                if !self
                    .first_call_done
                    .swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    // A 4xx-shaped message classifies non-retryable, so the
                    // first prompt fails after exactly one provider request.
                    anyhow::bail!("400 Bad Request: provider rejected the request");
                }
                Ok(zeroclaw_api::model_provider::ChatResponse {
                    text: Some("recovered".to_string()),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                })
            }
        }

        let cwd = tempfile::tempdir().unwrap();
        let image_path = cwd.path().join("rejected-live.png");
        std::fs::write(&image_path, valid_1x1_png()).unwrap();
        let marker = format!("look at this [IMAGE:{}]", image_path.display());

        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let server = Arc::new(AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));
        let session_id = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        {
            let session = server
                .sessions
                .lock()
                .await
                .get(&session_id)
                .cloned()
                .expect("new session must be active");
            session
                .session
                .lock()
                .await
                .agent
                .set_model_provider(Box::new(RejectingVisionProvider {
                    requests: Arc::clone(&requests),
                    first_call_done: StdArc::new(std::sync::atomic::AtomicBool::new(false)),
                }));
        }

        // Prompt 1: the image goes out and the provider rejects it.
        server
            .handle_session_prompt(
                &serde_json::json!({ "sessionId": session_id, "prompt": marker }),
                &serde_json::json!(1),
            )
            .await
            .expect_err("the rejected image must fail the turn");

        // Prompt 2, same active session: the rejected attachment must not be
        // re-attached.
        server
            .handle_session_prompt(
                &serde_json::json!({ "sessionId": session_id, "prompt": "just text now" }),
                &serde_json::json!(2),
            )
            .await
            .expect("the next prompt must reach the provider");

        let requests = requests.lock();
        assert_eq!(requests.len(), 2, "both prompts reached the provider");
        assert!(
            requests[0].iter().any(|m| m.content.contains("data:image")),
            "precondition: the first request carried the image: {:?}",
            requests[0]
        );
        for message in &requests[1] {
            assert!(
                !message.content.contains("data:image"),
                "the rejected attachment must not be re-attached to the next active request: {message:?}"
            );
            assert!(
                !message.content.contains("rejected-live.png"),
                "not even the marker text may survive into the next request: {message:?}"
            );
        }
        let omitted =
            zeroclaw_runtime::i18n::get_required_cli_string("turn-failed-attachment-omitted");
        assert!(
            requests[1]
                .iter()
                .any(|message| message.content.contains(&omitted)),
            "the seed should say an attachment was dropped: {:?}",
            requests[1]
        );

        // The client-visible durable transcript keeps the attachment.
        let stored = store
            .load_session(&session_id)
            .unwrap()
            .expect("session record exists");
        assert!(
            stored.messages.iter().any(
                |m| matches!(m, ConversationMessage::Chat(chat) if chat.content.contains("rejected-live.png"))
            ),
            "the failed turn's transcript must keep the attachment for client replay: {:?}",
            stored.messages
        );
    }

    // Use the real Qwen adapter behind ACP and reject every request containing
    // the same bad clip, rather than making a stub accept the second request.
    async fn rejected_video_recovers_acp_session(restore: bool) {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::method};
        use zeroclaw_api::model_provider::ConversationMessage;

        let cwd = tempfile::tempdir().unwrap();
        let bad = b"\0\0\0\x18ftypisom";
        assert!(zeroclaw_api::media::is_mp4_container(bad));
        let bad_url = format!("data:video/mp4;base64,{}", STANDARD.encode(bad));
        let good_url = format!(
            "data:video/mp4;base64,{}",
            STANDARD.encode(b"\0\0\0\x18ftypisom\0\0\0\0isommp42")
        );
        let http = MockServer::start().await;
        let rejected_url = bad_url.clone();
        Mock::given(method("POST"))
            .respond_with(move |request: &Request| {
                let body: serde_json::Value = request.body_json().unwrap();
                let has_rejected_video = body["messages"]
                    .as_array().unwrap().iter()
                    .filter_map(|m| m["content"].as_array()).flatten()
                    .any(|p| p["type"] == "video_url" && p["video_url"]["url"] == rejected_url);
                if has_rejected_video {
                    ResponseTemplate::new(400).set_body_json(serde_json::json!({
                        "error": {"message": "Invalid video: truncated MP4", "type": "invalid_request_error"}
                    }))
                } else if body["stream"] == true {
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string("data: {\"choices\":[{\"delta\":{\"content\":\"recovered\"}}]}\n\ndata: [DONE]\n\n")
                } else {
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "choices": [{"message": {"role": "assistant", "content": "recovered"}}]
                    }))
                }
            })
            .mount(&http)
            .await;

        let mut config = make_test_config(cwd.path());
        config.providers.models.qwen.insert(
            "test".into(),
            zeroclaw_config::schema::QwenModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    model: Some("qwen3.8-flash".into()),
                    api_key: Some("test-only".into()),
                    uri: Some(http.uri()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config
            .agents
            .insert("test-agent".into(), dispatchable_test_agent("qwen.test"));
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let server = AcpServer::new_with_store(
            config.clone(),
            AcpServerConfig::default(),
            Arc::clone(&store),
        );
        let session_id = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(), "agentAlias": "test-agent"
            }))
            .await
            .unwrap()["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        let marker = format!("describe rejected clip [VIDEO:{bad_url}]");
        server
            .handle_session_prompt(
                &serde_json::json!({"sessionId": session_id, "prompt": marker}),
                &serde_json::json!(1),
            )
            .await
            .expect_err("the provider must reject the bad video");

        let first_requests = http.received_requests().await.unwrap();
        assert!(
            !first_requests.is_empty(),
            "the failure must reach the Qwen HTTP boundary"
        );
        assert!(
            first_requests.iter().any(|r| {
                let body: serde_json::Value = r.body_json().unwrap();
                body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|m| m["content"].as_array())
                    .flatten()
                    .any(|p| p["type"] == "video_url" && p["video_url"]["url"] == bad_url)
            }),
            "the first request really carried the bad video"
        );

        let stored = store.load_session(&session_id).unwrap().unwrap();
        assert!(
            stored.messages.iter().any(
                |m| matches!(m, ConversationMessage::Chat(chat) if chat.content.contains(&marker))
            ),
            "the durable transcript must retain the original clip"
        );

        let server = if restore {
            let reopened =
                AcpServer::new_with_store(config, AcpServerConfig::default(), Arc::clone(&store));
            reopened
                .handle_session_load(&serde_json::json!({
                    "sessionId": session_id, "cwd": cwd.path().to_string_lossy()
                }))
                .await
                .unwrap();
            reopened
        } else {
            server
        };
        server
            .handle_session_prompt(
                &serde_json::json!({"sessionId": session_id, "prompt": "just text now"}),
                &serde_json::json!(2),
            )
            .await
            .expect("the next text-only prompt must succeed, not resend the rejected video");

        let requests = http.received_requests().await.unwrap();
        assert!(requests.len() > first_requests.len());
        let omitted =
            zeroclaw_runtime::i18n::get_required_cli_string("turn-failed-attachment-omitted");
        for request in &requests[first_requests.len()..] {
            let wire = std::str::from_utf8(&request.body).unwrap();
            assert!(
                !wire.contains(&bad_url),
                "the rejected input must not leave the session again"
            );
            assert!(
                wire.contains(&omitted),
                "the model must see the omission note"
            );
            assert!(
                wire.contains("describe rejected clip"),
                "the original caption must survive"
            );
        }

        // A subsequent new video is still accepted by the provider fixture.
        server.handle_session_prompt(
            &serde_json::json!({"sessionId": session_id, "prompt": format!("new clip [VIDEO:{good_url}]")}),
            &serde_json::json!(3),
        ).await.expect("new video input must still work");
        let requests = http.received_requests().await.unwrap();
        assert!(
            requests.last().is_some_and(|r| {
                let body: serde_json::Value = r.body_json().unwrap();
                body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|m| m["content"].as_array())
                    .flatten()
                    .any(|p| p["type"] == "video_url" && p["video_url"]["url"] == good_url)
            }),
            "the new video must still be sent"
        );
    }

    #[tokio::test]
    async fn rejected_video_recovers_live_acp_session() {
        rejected_video_recovers_acp_session(false).await;
    }

    #[tokio::test]
    async fn rejected_video_recovers_restored_acp_session() {
        rejected_video_recovers_acp_session(true).await;
    }

    #[tokio::test]
    async fn failed_image_with_tool_result_carrier_degrades_media_on_both_paths() {
        use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage};

        // A prompt-mode tool round appends its results as a user-role
        // `[Tool results]` carrier, and typed replay preserves it as an
        // ordinary user chat. A turn shaped `user(image) -> assistant(tool
        // request) -> user([Tool results] ...) -> failure` therefore hides its
        // opening prompt behind that carrier: a span selector that walks back
        // to "the last user message" starts at the carrier, misses the image
        // prompt, and leaves the rejected attachment in both the live history
        // and the restored seed. This regression drives that exact shape
        // through both repair paths with a vision-capable provider, which
        // retains historical image markers, so a clean next request is only
        // possible if the span reached the opening prompt.

        // ── Phase A: restore path ────────────────────────────────────
        let cwd = tempfile::tempdir().unwrap();
        let image_path = cwd.path().join("carrier-rejected.png");
        let file_bytes = valid_1x1_png();
        std::fs::write(&image_path, &file_bytes).unwrap();
        let marker = format!("look at this [IMAGE:{}]", image_path.display());

        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-carrier-failed-turn";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        store
            .append_turn(
                session_id,
                &AcpServer::failed_turn_transcript(vec![
                    ConversationMessage::Chat(ChatMessage::user(marker.clone())),
                    ConversationMessage::Chat(ChatMessage::assistant("let me read that file")),
                    ConversationMessage::Chat(ChatMessage::user(format!(
                        "[Tool results]\n{}",
                        String::from_utf8_lossy(&file_bytes)
                    ))),
                ]),
            )
            .unwrap();

        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));
        server
            .handle_session_load(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/load must succeed");

        let mut notifications = Vec::new();
        while let Ok(msg) = writer_rx.try_recv() {
            notifications.push(msg);
        }
        assert!(
            notifications
                .iter()
                .any(|n| n.contains("carrier-rejected.png")),
            "the client must still replay the attachment: {notifications:?}"
        );

        let restore_requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        {
            let session = server
                .sessions
                .lock()
                .await
                .get(session_id)
                .cloned()
                .expect("loaded session must be active");
            session
                .session
                .lock()
                .await
                .agent
                .set_model_provider(Box::new(RecordingVisionProvider {
                    requests: Arc::clone(&restore_requests),
                }));
        }
        server
            .handle_session_prompt(
                &serde_json::json!({ "sessionId": session_id, "prompt": "just text now" }),
                &serde_json::json!(2),
            )
            .await
            .expect("the next prompt must reach the provider");

        let omitted =
            zeroclaw_runtime::i18n::get_required_cli_string("turn-failed-attachment-omitted");
        {
            let restore_requests = restore_requests.lock();
            assert_eq!(restore_requests.len(), 1, "expected one provider request");
            for message in &restore_requests[0] {
                assert!(
                    !message.content.contains("data:image"),
                    "the restored seed must not re-attach the rejected image past the tool carrier: {message:?}"
                );
            }
            assert!(
                restore_requests[0]
                    .iter()
                    .any(|message| message.content.contains(&omitted)),
                "the restored seed should say an attachment was dropped: {:?}",
                restore_requests[0]
            );
        }

        // ── Phase B: live path through the real turn machinery ───────
        // The provider advertises vision (no marker stripping) but no native
        // tools (prompt mode). Round 0 requests a real auto-approved tool;
        // round 1 fails non-retryably, leaving the carrier in the failed
        // turn's history.
        struct PromptToolVisionProvider {
            requests: Arc<parking_lot::Mutex<Vec<Vec<ChatMessage>>>>,
            calls: std::sync::atomic::AtomicUsize,
            tool_call_response: String,
        }

        impl zeroclaw_api::attribution::Attributable for PromptToolVisionProvider {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Provider(
                    zeroclaw_api::attribution::ProviderKind::Model(
                        zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }

            fn alias(&self) -> &str {
                "PromptToolVisionProvider"
            }
        }

        #[async_trait]
        impl ModelProvider for PromptToolVisionProvider {
            fn capabilities(&self) -> zeroclaw_api::model_provider::ProviderCapabilities {
                zeroclaw_api::model_provider::ProviderCapabilities {
                    native_tool_calling: false,
                    vision: true,
                    ..Default::default()
                }
            }

            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("400 Bad Request: provider rejected the request")
            }

            async fn chat(
                &self,
                request: zeroclaw_api::model_provider::ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<zeroclaw_api::model_provider::ChatResponse> {
                let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.requests.lock().push(request.messages.to_vec());
                match call {
                    0 => Ok(zeroclaw_api::model_provider::ChatResponse {
                        text: Some(self.tool_call_response.clone()),
                        tool_calls: Vec::new(),
                        usage: None,
                        reasoning_content: None,
                    }),
                    1 => anyhow::bail!("400 Bad Request: provider rejected the request"),
                    _ => Ok(zeroclaw_api::model_provider::ChatResponse {
                        text: Some("recovered".to_string()),
                        tool_calls: Vec::new(),
                        usage: None,
                        reasoning_content: None,
                    }),
                }
            }
        }

        let live_cwd = tempfile::tempdir().unwrap();
        let live_image = live_cwd.path().join("carrier-live.png");
        std::fs::write(&live_image, &file_bytes).unwrap();
        let live_marker = format!("look at this [IMAGE:{}]", live_image.display());
        let tool_call_response = format!(
            "<tool_call>\n{{\"name\": \"file_read\", \"arguments\": {{\"path\": {}}}}}\n</tool_call>",
            serde_json::to_string(&live_image.display().to_string())
                .expect("a path string serializes to JSON")
        );

        let live_store = Arc::new(
            zeroclaw_infra::acp_session_store::AcpSessionStore::new(live_cwd.path()).unwrap(),
        );
        let live_server = Arc::new(AcpServer::new_with_store(
            make_test_config(live_cwd.path()),
            AcpServerConfig::default(),
            Arc::clone(&live_store),
        ));
        let live_session = live_server
            .handle_session_new(&serde_json::json!({
                "cwd": live_cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        let live_requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        {
            let session = live_server
                .sessions
                .lock()
                .await
                .get(&live_session)
                .cloned()
                .expect("new session must be active");
            session
                .session
                .lock()
                .await
                .agent
                .set_model_provider(Box::new(PromptToolVisionProvider {
                    requests: Arc::clone(&live_requests),
                    calls: std::sync::atomic::AtomicUsize::new(0),
                    tool_call_response,
                }));
        }

        // The image-bearing turn runs one prompt-mode tool round, then fails.
        live_server
            .handle_session_prompt(
                &serde_json::json!({ "sessionId": live_session, "prompt": live_marker }),
                &serde_json::json!(1),
            )
            .await
            .expect_err("the provider rejection must fail the turn");

        // Precondition: the failed turn really produced the carrier shape, and
        // the durable transcript still carries the attachment for the client.
        let stored = live_store
            .load_session(&live_session)
            .unwrap()
            .expect("session record exists");
        assert!(
            stored
                .messages
                .iter()
                .any(|m| matches!(m, ConversationMessage::Chat(chat)
                    if chat.role == "user" && chat.content.starts_with("[Tool results]"))),
            "precondition: the failed turn must contain a prompt-mode tool-result carrier: {:?}",
            stored.messages
        );
        assert!(
            stored.messages.iter().any(
                |m| matches!(m, ConversationMessage::Chat(chat) if chat.content.contains("carrier-live.png"))
            ),
            "the failed turn's transcript must keep the attachment for client replay: {:?}",
            stored.messages
        );

        // The next active prompt must not re-attach the rejected image.
        live_server
            .handle_session_prompt(
                &serde_json::json!({ "sessionId": live_session, "prompt": "just text now" }),
                &serde_json::json!(2),
            )
            .await
            .expect("the next prompt must reach the provider");

        let live_requests = live_requests.lock();
        assert_eq!(
            live_requests.len(),
            3,
            "two requests for the failed turn (tool round + failure), one for the next prompt: {:?}",
            live_requests.len()
        );
        assert!(
            live_requests[0]
                .iter()
                .any(|m| m.content.contains("data:image")),
            "precondition: the first request carried the image"
        );
        for message in &live_requests[2] {
            assert!(
                !message.content.contains("data:image"),
                "the rejected image must not be re-attached past the tool carrier: {message:?}"
            );
        }
        assert!(
            live_requests[2]
                .iter()
                .any(|message| message.content.contains(&omitted)),
            "the live seed should say an attachment was dropped: {:?}",
            live_requests[2]
        );
    }

    #[tokio::test]
    async fn session_load_aligns_replay_with_repaired_trimmed_seed() {
        use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage, ToolCall};

        // The C1 witness, composed: an older failed turn (user prompt,
        // unmatched native call, durable failure sentinel) followed by a newer
        // complete turn, restored under a history cap that retains only the
        // newer turn. Repair removes the unmatched call from the provider
        // seed, so the seed and the stored transcript stop sharing row
        // positions; replay must follow the seed's retained boundary back to
        // the original stored row instead of skipping a scalar count of stored
        // rows — which would replay the older failure sentinel and drift from
        // the provider's retained history.

        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-trim-repair-alignment";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        store
            .append_turn(
                session_id,
                &AcpServer::failed_turn_transcript(vec![
                    ConversationMessage::Chat(ChatMessage::user("older prompt before the failure")),
                    ConversationMessage::AssistantToolCalls {
                        text: None,
                        tool_calls: vec![ToolCall {
                            id: "toolu_orphan_trim".to_string(),
                            name: "shell".to_string(),
                            arguments: "{}".to_string(),
                            extra_content: None,
                        }],
                        reasoning_content: None,
                    },
                ]),
            )
            .unwrap();
        store
            .append_turn(
                session_id,
                &[
                    ConversationMessage::Chat(ChatMessage::user("newer complete question")),
                    ConversationMessage::Chat(ChatMessage::assistant("newer complete answer")),
                ],
            )
            .unwrap();

        // The cap retains only the newer turn: after repair the seed body is
        // [older user, older failure sentinel, newer user, newer assistant],
        // two complete turns, and a one-turn cap drops the older one whole.
        let mut config = make_test_config(cwd.path());
        config
            .runtime_profiles
            .get_mut("default")
            .unwrap()
            .max_history_messages = Some(1);
        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            config,
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));

        server
            .handle_session_load(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect("session/load must succeed");

        let mut notifications = Vec::new();
        while let Ok(message) = writer_rx.try_recv() {
            notifications.push(serde_json::from_str::<serde_json::Value>(&message).unwrap());
        }
        let old_sentinel = zeroclaw_runtime::i18n::get_required_cli_string("turn-failed");
        let replayed_text = |notifications: &[serde_json::Value]| {
            notifications
                .iter()
                .filter_map(|n| {
                    n["params"]["update"]["content"]["text"]
                        .as_str()
                        .map(ToString::to_string)
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let replayed = replayed_text(&notifications);
        assert!(
            replayed.contains("newer complete question")
                && replayed.contains("newer complete answer"),
            "client replay must start at the retained newer turn: {replayed:?}"
        );
        assert!(
            !replayed.contains("older prompt before the failure")
                && !replayed.contains(&old_sentinel),
            "client replay must not resurrect the trimmed older failed turn: {replayed:?}"
        );
        assert!(
            !replayed.contains("toolu_orphan_trim"),
            "the unmatched call's turn was trimmed; its rows are not replayed: {replayed:?}"
        );

        // The provider seed contains exactly the retained safe turn.
        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let session = server
            .sessions
            .lock()
            .await
            .get(session_id)
            .cloned()
            .expect("loaded session must be active");
        session
            .session
            .lock()
            .await
            .agent
            .set_model_provider(Box::new(RecordingNativeProvider {
                requests: Arc::clone(&requests),
            }));
        server
            .handle_session_prompt(
                &serde_json::json!({ "sessionId": session_id, "prompt": "continue from the retained turn" }),
                &serde_json::json!(2),
            )
            .await
            .expect("the next prompt must reach the provider");

        let requests = requests.lock();
        assert_eq!(requests.len(), 1, "expected exactly one provider request");
        let seed_text = requests[0]
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            seed_text.contains("newer complete question")
                && seed_text.contains("newer complete answer"),
            "the provider seed must retain the safe newer turn: {seed_text:?}"
        );
        assert!(
            !seed_text.contains("older prompt before the failure")
                && !seed_text.contains(&old_sentinel)
                && !seed_text.contains("toolu_orphan_trim"),
            "the provider seed must exclude the repaired, trimmed older turn: {seed_text:?}"
        );
    }

    #[tokio::test]
    async fn rejected_restore_does_not_leak_a_finalization_gate() {
        // `session_gate` creates its entry on a miss and a restore must take it
        // before the existence check, so a client that asks for session ids that
        // do not exist could otherwise grow `session_gates` without bound.
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let server = Arc::new(AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));

        for id in ["ghost-load-1", "ghost-load-2"] {
            server
                .handle_session_load(&serde_json::json!({
                    "sessionId": id,
                    "cwd": cwd.path().to_string_lossy()
                }))
                .await
                .expect_err("loading an unknown session must fail");
        }
        server
            .handle_session_resume(&serde_json::json!({
                "sessionId": "ghost-resume",
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect_err("resuming an unknown session must fail");

        assert!(
            server.session_gates.lock().unwrap().is_empty(),
            "rejected restores left gates behind: {:?}",
            server
                .session_gates
                .lock()
                .unwrap()
                .keys()
                .collect::<Vec<_>>()
        );
    }

    async fn live_session_with_prompt_gate(server: &AcpServer, cwd: &std::path::Path) -> String {
        let session_id = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .expect("session id")
            .to_string();
        let session = server
            .sessions
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .expect("session must be registered");
        session.session.lock().await.agent = acp_test_agent(cwd.to_path_buf());
        let _ = server
            .handle_session_prompt(
                &serde_json::json!({ "sessionId": session_id, "prompt": "hello" }),
                &serde_json::json!(1),
            )
            .await;
        session_id
    }

    #[tokio::test]
    async fn idle_reaper_reclaims_finalization_gate() {
        // Close and stop already reclaim a session's gate. An idle timeout
        // used to drop only the live map entry, leaving the gate behind for
        // every expired session that was never explicitly closed.
        let cwd = tempfile::tempdir().unwrap();
        let server = Arc::new(AcpServer::new(
            make_test_config(cwd.path()),
            AcpServerConfig {
                session_timeout_secs: 0,
                ..Default::default()
            },
        ));
        let session_id = live_session_with_prompt_gate(&server, cwd.path()).await;
        assert!(
            server
                .session_gates
                .lock()
                .unwrap()
                .contains_key(&session_id),
            "a completed prompt must leave a finalization gate for the live session"
        );

        tokio::time::sleep(Duration::from_millis(5)).await;
        server.reap_expired_sessions().await;

        assert!(
            !server.sessions.lock().await.contains_key(&session_id),
            "idle timeout must remove the expired live session"
        );
        assert!(
            server.session_gates.lock().unwrap().is_empty(),
            "idle reap must reclaim the finalization gate: {:?}",
            server
                .session_gates
                .lock()
                .unwrap()
                .keys()
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn idle_reaper_keeps_gate_for_unexpired_session() {
        let cwd = tempfile::tempdir().unwrap();
        let server = Arc::new(AcpServer::new(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
        ));
        let session_id = live_session_with_prompt_gate(&server, cwd.path()).await;

        server.reap_expired_sessions().await;

        assert!(
            server.sessions.lock().await.contains_key(&session_id),
            "a recently active session must survive idle reaping"
        );
        assert!(
            server
                .session_gates
                .lock()
                .unwrap()
                .contains_key(&session_id),
            "reaping must not drop the gate of a session that is still live"
        );
    }

    #[tokio::test]
    async fn idle_reaper_skips_session_with_in_flight_lock() {
        let cwd = tempfile::tempdir().unwrap();
        let server = Arc::new(AcpServer::new(
            make_test_config(cwd.path()),
            AcpServerConfig {
                session_timeout_secs: 0,
                ..Default::default()
            },
        ));
        let session_id = live_session_with_prompt_gate(&server, cwd.path()).await;
        tokio::time::sleep(Duration::from_millis(5)).await;

        let session_arc = server
            .sessions
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .expect("session must be active");
        let _session_guard = session_arc.session.lock().await;
        server.reap_expired_sessions().await;

        assert!(
            server.sessions.lock().await.contains_key(&session_id),
            "a session whose inner lock is held is not idle and must not be reaped"
        );
        assert!(
            server
                .session_gates
                .lock()
                .unwrap()
                .contains_key(&session_id),
            "skipping a busy session must leave its finalization gate in place"
        );
    }

    #[tokio::test]
    async fn idle_reaped_session_can_reload_and_close_reclaims_gate() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let server = Arc::new(AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig {
                session_timeout_secs: 0,
                ..Default::default()
            },
            Arc::clone(&store),
        ));
        let session_id = live_session_with_prompt_gate(&server, cwd.path()).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        server.reap_expired_sessions().await;
        assert!(
            server.session_gates.lock().unwrap().is_empty(),
            "idle reap must reclaim the gate before a later restore"
        );

        server
            .handle_session_load(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("a reaped session must still restore from the durable store");
        server
            .handle_session_close(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect("close after restore must succeed");
        assert!(
            server.session_gates.lock().unwrap().is_empty(),
            "close after an idle-reaped restore must reclaim the replacement gate"
        );
    }

    fn shared_lifecycle_server(
        config: Config,
        store: Arc<zeroclaw_infra::acp_session_store::AcpSessionStore>,
        domain: Arc<AcpLifecycleDomain>,
    ) -> Arc<AcpServer> {
        let (writer_tx, _rx) = tokio::sync::mpsc::channel::<String>(8);
        let server = Arc::new(
            AcpServer::new_with_writer_and_store(
                config,
                AcpServerConfig::default(),
                writer_tx,
                store,
            )
            .with_lifecycle_domain(domain),
        );
        server.arm_live_holder();
        server
    }

    #[tokio::test]
    async fn shared_lifecycle_rejects_load_while_another_connection_owns_session() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let domain = Arc::new(AcpLifecycleDomain::default());
        let owner = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );
        let other = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );

        let session_id = owner
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        let err = other
            .handle_session_load(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect_err("a second connection must not restore a live session");
        let busy = Some(serde_json::json!({"code": "SESSION_ALREADY_ACTIVE"}));
        assert_eq!(err.wire_data(), busy);
        let params = serde_json::json!({"sessionId": session_id});
        let resume = other.handle_session_resume(&params).await.unwrap_err();
        assert_eq!(resume.code, INVALID_PARAMS);
        assert_eq!(resume.wire_data(), busy);
        let duplicate = owner.handle_session_resume(&params).await.unwrap_err();
        assert_eq!(duplicate.wire_data(), None);

        owner.mark_disconnected();
        let draining = other.handle_session_resume(&params).await.unwrap_err();
        assert_eq!(draining.wire_data(), None);
        assert_eq!(err.code, INVALID_PARAMS);
        assert!(
            err.message.contains("already active"),
            "cross-connection restore must use the already-active rejection: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn webchat_conflict_only_identifies_a_live_operator_session() {
        let cwd = tempfile::tempdir().unwrap();
        let domain = Arc::new(AcpLifecycleDomain::default());
        let server = |principal: Option<String>| {
            let server = Arc::new(
                AcpServer::new(make_test_config(cwd.path()), AcpServerConfig::default())
                    .with_lifecycle_domain(Arc::clone(&domain))
                    .with_allow_webchat_policy(true)
                    .with_principal_id(principal),
            );
            server.arm_live_holder();
            server
        };
        let owner = server(None);
        let other = server(None);
        let scoped = server(Some("scoped-user".into()));
        let id = Uuid::new_v4().to_string();
        let params = serde_json::json!({
            "agentAlias": "test-agent",
            "interactionSurface": "webchat",
            "_meta": {"zeroclaw": {"sessionId": id}},
        });
        assert!(owner.claim_session(&id));
        let pending = other.handle_session_new(&params).await.unwrap_err();
        assert_eq!(pending.wire_data(), None);
        owner.release_session_claim(&id);

        owner.handle_session_new(&params).await.unwrap();
        let conflict = other.handle_session_new(&params).await.unwrap_err();
        assert_eq!(conflict.code, INVALID_PARAMS);
        assert_eq!(
            conflict.wire_data(),
            Some(serde_json::json!({"code": "SESSION_ALREADY_ACTIVE"}))
        );
        let denied = scoped.handle_session_new(&params).await.unwrap_err();
        assert_eq!(denied.wire_data(), None);
    }

    #[tokio::test]
    async fn shared_lifecycle_allows_load_after_owner_closes() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let domain = Arc::new(AcpLifecycleDomain::default());
        let owner = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );
        let other = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );

        let session_id = owner
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        owner
            .handle_session_close(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect("owner close must succeed");

        other
            .handle_session_load(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("another connection must restore after the owner closes");
    }

    #[tokio::test]
    async fn shared_lifecycle_load_waits_for_other_connection_prompt_commit() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let domain = Arc::new(AcpLifecycleDomain::default());
        let owner = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );
        let other = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );

        let session_id = owner
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        {
            let session = owner
                .sessions
                .lock()
                .await
                .get(&session_id)
                .cloned()
                .expect("session must be active");
            session.session.lock().await.agent = acp_test_agent(cwd.path().to_path_buf());
        }

        let before = store
            .load_session(&session_id)
            .unwrap()
            .expect("session record exists")
            .messages
            .len();

        let session_arc = owner
            .sessions
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .expect("session must be active");
        let session_guard = session_arc.session.lock().await;

        let prompt_server = Arc::clone(&owner);
        let prompt_sid = session_id.clone();
        let prompt = zeroclaw_spawn::spawn!(async move {
            prompt_server
                .handle_session_prompt(
                    &serde_json::json!({ "sessionId": prompt_sid, "prompt": "hi" }),
                    &serde_json::json!(1),
                )
                .await
        });

        let gate = owner.session_gate(&session_id);
        loop {
            if gate.try_lock().is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
        drop(gate);

        let params = serde_json::json!({"sessionId": session_id});
        let membership = owner.sessions.lock().await;
        let mut resume = Box::pin(other.handle_session_resume(&params));
        assert!(futures_util::poll!(&mut resume).is_pending());
        drop(membership);
        let busy = tokio::time::timeout(Duration::from_secs(1), resume)
            .await
            .expect("a second tab must learn the session is busy while the prompt holds the gate")
            .unwrap_err();
        assert_eq!(
            busy.wire_data(),
            Some(serde_json::json!({"code": "SESSION_ALREADY_ACTIVE"}))
        );

        let load_server = Arc::clone(&other);
        let load_sid = session_id.clone();
        let load_cwd = cwd.path().to_string_lossy().to_string();
        let load = zeroclaw_spawn::spawn!(async move {
            load_server
                .handle_session_load(&serde_json::json!({
                    "sessionId": load_sid,
                    "cwd": load_cwd
                }))
                .await
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !load.is_finished(),
            "restore on another connection must wait for the in-flight prompt gate"
        );

        drop(session_guard);
        prompt
            .await
            .unwrap()
            .expect_err("empty terminal provider must fail the prompt after persistence");
        let err = load
            .await
            .unwrap()
            .expect_err("restore must still reject while the owner connection holds the session");
        assert_eq!(err.code, INVALID_PARAMS);

        let after_prompt = store
            .load_session(&session_id)
            .unwrap()
            .expect("session record exists")
            .messages
            .len();
        assert!(
            after_prompt > before,
            "the waiting restore must observe the committed prompt transcript"
        );

        owner
            .handle_session_close(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect("owner close must succeed");
        other
            .handle_session_load(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("restore after close must succeed");
    }

    #[tokio::test]
    async fn connection_release_lets_another_connection_restore() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let domain = Arc::new(AcpLifecycleDomain::default());
        let owner = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );
        let other = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );

        let session_id = owner
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        owner.release_connection().await;

        other
            .handle_session_load(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("disconnect release must let another connection restore");
    }

    async fn two_session_connections(
        cwd: &std::path::Path,
    ) -> (Arc<AcpServer>, Arc<AcpServer>, String, String) {
        let (owner, replacement, first) = connected_session_pair(cwd).await;
        let second = owner
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .unwrap()["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        (owner, replacement, first, second)
    }

    #[tokio::test]
    async fn disconnect_releases_idle_session_while_another_prompt_is_pending() {
        let cwd = tempfile::tempdir().unwrap();
        let (owner, replacement, busy_id, idle_id) = two_session_connections(cwd.path()).await;

        // Hold A from gateway admission through disconnect. Its turn must
        // retain the lease even before the prompt task takes its gate.
        let accepted = owner.accept_gateway_request(&busy_id);
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        let mut run = std::pin::pin!(Arc::clone(&owner).run_messages(rx));
        assert!(futures_util::poll!(&mut run).is_pending());
        assert!(owner.has_gateway_session(&busy_id).await);
        replacement
            .handle_session_resume(&serde_json::json!({ "sessionId": idle_id }))
            .await
            .expect("idle B must resume while A is still pending");
        drop(accepted);
        run.await.unwrap();
        assert_eq!(owner.session_owner(&busy_id), None);
        assert_eq!(owner.session_owner(&idle_id), Some(replacement.owner_id));
    }

    #[tokio::test]
    async fn adopted_session_gate_does_not_delay_a_later_idle_session() {
        let cwd = tempfile::tempdir().unwrap();
        let (owner, replacement, a, b) = two_session_connections(cwd.path()).await;
        let first = owner.accept_gateway_request(&a);
        let second = owner.accept_gateway_request(&b);
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        let mut run = std::pin::pin!(Arc::clone(&owner).run_messages(rx));
        assert!(futures_util::poll!(&mut run).is_pending());
        replacement
            .try_adopt_disconnected_session(&owner, &a)
            .await
            .expect("replacement adopts A");

        // A new prompt owns A's gate when the old connection starts draining A.
        let gate = replacement.session_gate(&a);
        let prompt = gate.lock().await;
        drop(first);
        assert!(futures_util::poll!(&mut run).is_pending());
        assert!(owner.has_gateway_session(&b).await);
        drop(second);
        assert!(futures_util::poll!(&mut run).is_pending());
        replacement
            .handle_session_resume(&serde_json::json!({ "sessionId": b }))
            .await
            .expect("B must resume without waiting for the replacement's prompt on A");
        drop(prompt);
        run.await.unwrap();
        assert_eq!(owner.session_owner(&a), Some(replacement.owner_id));
    }

    #[tokio::test]
    async fn queued_close_survives_disconnect_without_pinning_other_sessions() {
        let cwd = tempfile::tempdir().unwrap();
        let (owner, replacement, a, b) = two_session_connections(cwd.path()).await;
        let queued = owner.accept_gateway_request(&a);
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        let mut run = std::pin::pin!(Arc::clone(&owner).run_messages(rx));
        assert!(futures_util::poll!(&mut run).is_pending());
        replacement
            .handle_session_resume(&serde_json::json!({ "sessionId": b }))
            .await
            .expect("queued close of A must not keep B open");
        let frame = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "session/close", "params": { "session_id": a }
        });
        queued.dispatch_queued(&frame.to_string()).await;
        // The task has been spawned but has not run on this thread yet.
        assert!(futures_util::poll!(&mut run).is_pending());
        assert!(owner.has_gateway_session(&a).await);
        run.await.unwrap();
        assert_eq!(owner.session_owner(&a), None);
    }

    #[tokio::test]
    async fn disconnect_waits_for_accepted_gateway_prompt() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let domain = Arc::new(AcpLifecycleDomain::default());
        let owner = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );
        let session_id = owner
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        {
            let session = owner
                .sessions
                .lock()
                .await
                .get(&session_id)
                .cloned()
                .expect("session must be active");
            session.session.lock().await.agent = acp_test_agent(cwd.path().to_path_buf());
        }

        let (input_tx, input_rx) = tokio::sync::mpsc::channel::<String>(4);
        let runner = Arc::clone(&owner);
        let run = zeroclaw_spawn::spawn!(async move { runner.run_messages(input_rx).await });
        let accepted = owner.accept_gateway_request(&session_id);
        drop(input_tx);

        tokio::time::timeout(Duration::from_secs(1), async {
            while owner.connection_live.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("disconnect must mark the connection gone");
        assert!(
            owner.has_gateway_session(&session_id).await,
            "disconnect must keep the session while an accepted gateway prompt is outstanding"
        );

        let prompt = owner
            .handle_session_prompt(
                &serde_json::json!({ "sessionId": session_id, "prompt": "hi" }),
                &serde_json::json!(1),
            )
            .await;
        let err = prompt.expect_err("empty terminal provider must fail after the session is found");
        assert_ne!(
            err.code, SESSION_NOT_FOUND,
            "accepted prompt must still see its session after disconnect: {}",
            err.message
        );

        drop(accepted);
        run.await
            .expect("run_messages join")
            .expect("run_messages must finish after the accepted prompt");
        assert!(
            !owner.has_gateway_session(&session_id).await,
            "connection release must run after the accepted prompt finishes"
        );
    }

    async fn connected_session_pair(
        cwd: &std::path::Path,
    ) -> (Arc<AcpServer>, Arc<AcpServer>, String) {
        let store = Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd).unwrap());
        let domain = Arc::new(AcpLifecycleDomain::default());
        let owner = shared_lifecycle_server(
            make_test_config(cwd),
            Arc::clone(&store),
            Arc::clone(&domain),
        );
        let replacement = shared_lifecycle_server(make_test_config(cwd), store, domain);
        let session_id = owner
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .unwrap()["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        (owner, replacement, session_id)
    }

    async fn assert_queued_cleanup_keeps_replacement_channel(stop: bool) {
        let cwd = tempfile::tempdir().unwrap();
        let (owner, replacement, session_id) = connected_session_pair(cwd.path()).await;
        owner.mark_disconnected();

        // A request on the old socket waits behind a prompt while the new
        // connection adopts the session without waiting for that prompt.
        let gate = owner.session_gate(&session_id);
        let prompt = gate.lock().await;
        let params = serde_json::json!({ "sessionId": session_id });
        let mut cleanup = std::pin::pin!(async {
            if stop {
                owner.handle_session_stop(&params).await
            } else {
                owner.handle_session_close(&params).await
            }
        });
        assert!(futures_util::poll!(&mut cleanup).is_pending());
        tokio::time::timeout(
            Duration::from_secs(5),
            replacement.try_adopt_disconnected_session(&owner, &session_id),
        )
        .await
        .expect("adoption must not wait for the prompt gate")
        .expect("reconnect must adopt the live session");
        let live = Arc::clone(&replacement.sessions.lock().await[&session_id]);
        let handles = live.session.lock().await.agent.channel_handles().clone();
        let adopted = handles.get_channel("acp").expect("replacement channel");

        drop(prompt);
        cleanup.await.expect("old connection finishes cleanup");
        assert!(!owner.sessions.lock().await.contains_key(&session_id));
        assert_eq!(owner.session_owner(&session_id), Some(replacement.owner_id));
        let remaining = handles
            .get_channel("acp")
            .expect("replacement channel lost");
        assert!(Arc::ptr_eq(&adopted, &remaining));

        if stop {
            replacement.handle_session_stop(&params).await.unwrap();
        } else {
            replacement.handle_session_close(&params).await.unwrap();
        }
        assert!(handles.get_channel("acp").is_none());
        assert_eq!(owner.session_owner(&session_id), None);
    }

    #[tokio::test]
    async fn reconnect_keeps_replacement_channel_during_queued_close() {
        assert_queued_cleanup_keeps_replacement_channel(false).await;
    }

    #[tokio::test]
    async fn reconnect_keeps_replacement_channel_during_queued_stop() {
        assert_queued_cleanup_keeps_replacement_channel(true).await;
    }

    #[tokio::test]
    async fn reconnect_keeps_replacement_channel_during_disconnect() {
        let cwd = tempfile::tempdir().unwrap();
        let (owner, replacement, session_id) = connected_session_pair(cwd.path()).await;
        owner.mark_disconnected();

        // Let cleanup snapshot its sessions, then park it behind the prompt gate.
        let gate = owner.session_gate(&session_id);
        let prompt = gate.lock().await;
        let mut cleanup = std::pin::pin!(owner.release_connection());
        assert!(futures_util::poll!(&mut cleanup).is_pending());

        // Queue adoption first on the holder's map. Cleanup can now pass the
        // gate, but cannot remove the entry until adoption has seen it.
        let sessions = owner.sessions.lock().await;
        let live = Arc::clone(&sessions[&session_id]);
        let mut adopt =
            std::pin::pin!(replacement.try_adopt_disconnected_session(&owner, &session_id));
        assert!(futures_util::poll!(&mut adopt).is_pending());
        drop(prompt);
        assert!(futures_util::poll!(&mut cleanup).is_pending());
        drop(sessions);

        tokio::time::timeout(Duration::from_secs(5), adopt)
            .await
            .expect("adoption must not wait for the gate held by cleanup")
            .expect("the reconnect wins the handoff");
        let handles = live.session.lock().await.agent.channel_handles().clone();
        let adopted = handles.get_channel("acp").expect("replacement channel");
        cleanup.await;
        let remaining = handles
            .get_channel("acp")
            .expect("cleanup removed the replacement channel");
        assert!(Arc::ptr_eq(&adopted, &remaining));
    }

    #[tokio::test]
    async fn same_principal_reconnect_adopts_live_session_without_waiting_for_gate() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let domain = Arc::new(AcpLifecycleDomain::default());
        let owner = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );
        let replacement = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );
        let stranger = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );

        let session_id = owner
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        let gate = owner.session_gate(&session_id);
        let held = gate.lock().await;
        owner.mark_disconnected();

        let adopted = tokio::time::timeout(
            Duration::from_millis(200),
            replacement.try_adopt_disconnected_session(&owner, &session_id),
        )
        .await
        .expect("same-principal adopt must not wait for the prompt gate");
        assert!(
            adopted.is_some(),
            "same-principal reconnect must adopt the live session"
        );
        assert!(
            replacement.has_gateway_session(&session_id).await,
            "adopted reconnect must expose the live session for reattach"
        );
        assert!(
            stranger
                .try_adopt_disconnected_session(&owner, &session_id)
                .await
                .is_none(),
            "a later connection must not adopt a session already transferred"
        );

        let load_params = serde_json::json!({
            "sessionId": session_id,
            "cwd": cwd.path().to_string_lossy().into_owned()
        });
        let load = stranger.handle_session_load(&load_params);
        tokio::pin!(load);
        tokio::select! {
            result = &mut load => {
                panic!("restore must still wait for the held prompt gate: {result:?}");
            }
            () = tokio::time::sleep(Duration::from_millis(30)) => {}
        }

        drop(held);
        drop(gate);
        let err = load
            .await
            .expect_err("another connection must not restore an adopted live session");
        assert_eq!(err.code, INVALID_PARAMS);
        assert!(
            replacement.has_gateway_session(&session_id).await,
            "the adopted session must stay live after the original gate frees"
        );
    }

    #[tokio::test]
    async fn scoped_adopt_rejects_a_different_connection_agent() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let domain = Arc::new(AcpLifecycleDomain::default());
        let owner = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );
        let (writer_tx, _rx) = tokio::sync::mpsc::channel::<String>(8);
        let other_agent = Arc::new(
            AcpServer::new_with_writer_and_store(
                make_test_config(cwd.path()),
                AcpServerConfig::default(),
                writer_tx,
                Arc::clone(&store),
            )
            .with_lifecycle_domain(Arc::clone(&domain))
            .with_principal_id(None)
            .with_connection_default_agent(Some("other-agent".to_string()))
            .with_scoped_grants(Some(Arc::new(|| {
                Some(zeroclaw_api::grants::ResolvedGrants::none())
            }))),
        );
        other_agent.arm_live_holder();

        let session_id = owner
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        owner.mark_disconnected();

        assert!(
            other_agent
                .try_adopt_disconnected_session(&owner, &session_id)
                .await
                .is_none(),
            "a scoped socket for another agent must not adopt this session"
        );
        assert!(
            !other_agent.has_gateway_session(&session_id).await,
            "rejected adoption must not publish the live session"
        );
    }

    #[tokio::test]
    async fn adopted_session_load_replays_saved_history() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let domain = Arc::new(AcpLifecycleDomain::default());
        let owner = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );
        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let replacement = Arc::new(
            AcpServer::new_with_writer_and_store(
                make_test_config(cwd.path()),
                AcpServerConfig::default(),
                writer_tx,
                Arc::clone(&store),
            )
            .with_lifecycle_domain(Arc::clone(&domain)),
        );
        replacement.arm_live_holder();

        let session_id = owner
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        store
            .append_turn(
                &session_id,
                &[
                    ConversationMessage::Chat(ChatMessage::user("hello")),
                    ConversationMessage::Chat(ChatMessage::assistant("hi there")),
                ],
            )
            .unwrap();
        owner.mark_disconnected();

        replacement
            .try_adopt_disconnected_session(&owner, &session_id)
            .await
            .expect("same-principal adopt must succeed");
        replacement.replay_loaded_session_history(&session_id).await;

        let mut notifications = Vec::new();
        while let Ok(msg) = writer_rx.try_recv() {
            notifications.push(msg);
        }
        assert_eq!(
            notifications.len(),
            2,
            "adopted session/load must replay saved history: {notifications:?}"
        );
        let first: serde_json::Value = serde_json::from_str(&notifications[0]).unwrap();
        assert_eq!(first["params"]["update"]["content"]["text"], "hello");
        let second: serde_json::Value = serde_json::from_str(&notifications[1]).unwrap();
        assert_eq!(second["params"]["update"]["content"]["text"], "hi there");
        replacement
            .write_rpc_result(serde_json::json!(7), serde_json::json!({}))
            .await;
        let reply = writer_rx
            .try_recv()
            .expect("adopted session/load reply must follow history on the same writer");
        let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["id"], 7);
        assert!(reply["result"].is_object(), "{reply}");
        assert!(
            writer_rx.try_recv().is_err(),
            "history and the load reply must share one ordered writer"
        );
    }

    #[tokio::test]
    async fn no_store_adopt_authorizes_while_the_session_lock_is_held() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let domain = Arc::new(AcpLifecycleDomain::default());
        let owner = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );
        let (writer_tx, _rx) = tokio::sync::mpsc::channel::<String>(8);
        let replacement = Arc::new(
            AcpServer::new_with_writer(
                make_test_config(cwd.path()),
                AcpServerConfig::default(),
                writer_tx,
            )
            .with_lifecycle_domain(Arc::clone(&domain))
            .with_connection_default_agent(Some("test-agent".to_string()))
            .with_scoped_grants(Some(Arc::new(|| {
                Some(zeroclaw_api::grants::ResolvedGrants::all())
            }))),
        );
        replacement.arm_live_holder();
        let (other_tx, _other_rx) = tokio::sync::mpsc::channel::<String>(8);
        let other_agent = Arc::new(
            AcpServer::new_with_writer(
                make_test_config(cwd.path()),
                AcpServerConfig::default(),
                other_tx,
            )
            .with_lifecycle_domain(Arc::clone(&domain))
            .with_connection_default_agent(Some("other-agent".to_string()))
            .with_scoped_grants(Some(Arc::new(|| {
                Some(zeroclaw_api::grants::ResolvedGrants::all())
            }))),
        );
        other_agent.arm_live_holder();

        let session_id = owner
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        let session_arc = owner
            .sessions
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .expect("session must be active");
        let _session_guard = session_arc.session.lock().await;
        owner.mark_disconnected();

        assert_eq!(
            session_arc.agent_alias.as_ref(),
            "test-agent",
            "the canonical alias must stay readable while the turn holds the session lock"
        );
        assert!(
            other_agent
                .try_adopt_disconnected_session(&owner, &session_id)
                .await
                .is_none(),
            "a no-store socket for another agent must not adopt this session"
        );
        replacement
            .try_adopt_disconnected_session(&owner, &session_id)
            .await
            .expect("no-store reconnect must adopt while the turn holds the session lock");
        assert!(
            replacement.has_gateway_session(&session_id).await,
            "adopted no-store reconnect must expose the live session"
        );
        assert_eq!(
            replacement
                .sessions
                .lock()
                .await
                .get(&session_id)
                .expect("adopted session must be live")
                .agent_alias
                .as_ref(),
            "test-agent"
        );
    }

    #[tokio::test]
    async fn second_reconnect_adopts_from_the_current_live_holder() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let domain = Arc::new(AcpLifecycleDomain::default());
        let owner = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );
        let first = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );
        let second = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );
        let session_id = owner
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        owner.mark_disconnected();
        first
            .try_adopt_disconnected_session(&owner, &session_id)
            .await
            .expect("first reconnect must adopt");
        let live = Arc::clone(&first.sessions.lock().await[&session_id]);
        let handles = live.session.lock().await.agent.channel_handles().clone();
        let previous = handles.get_channel("acp").expect("first reconnect channel");
        first.mark_disconnected();

        let adopted = tokio::time::timeout(
            Duration::from_millis(200),
            second.try_adopt_disconnected_session(&owner, &session_id),
        )
        .await
        .expect("second reconnect must not wait for the prompt gate");
        assert!(
            adopted.is_some(),
            "second reconnect must adopt from the current live holder"
        );
        assert!(second.has_gateway_session(&session_id).await);

        // Resume the first reconnect's delayed registration after the second
        // has bound its channel, but before the first has released its map.
        let mut session = live.session.lock().await;
        let current = handles
            .get_channel("acp")
            .expect("second reconnect channel");
        assert!(!Arc::ptr_eq(&previous, &current));
        first
            .register_session_channel(&session_id, &live, &mut session.agent)
            .await;
        let remaining = handles.get_channel("acp").expect("current channel");
        assert!(
            Arc::ptr_eq(&current, &remaining),
            "stale reconnect replaced the current channel"
        );
    }

    #[tokio::test]
    async fn idle_reaper_does_not_keep_stopped_server_alive() {
        let cwd = tempfile::tempdir().unwrap();
        let server = Arc::new(AcpServer::new(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
        ));
        let weak = Arc::downgrade(&server);
        server.spawn_session_reaper();
        drop(server);
        tokio::task::yield_now().await;
        assert!(
            weak.upgrade().is_none(),
            "dropping the last server handle must drop the server while the reaper task is still scheduled"
        );
    }

    async fn assert_same_connection_restore_keeps_claim_after_release(stop: bool) {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let domain = Arc::new(AcpLifecycleDomain::default());
        let owner = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );
        let other = shared_lifecycle_server(
            make_test_config(cwd.path()),
            Arc::clone(&store),
            Arc::clone(&domain),
        );

        let session_id = owner
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        domain.set_claim_release_barrier(Arc::clone(&barrier));

        let release_server = Arc::clone(&owner);
        let release_sid = session_id.clone();
        let release = zeroclaw_spawn::spawn!(async move {
            if stop {
                release_server
                    .handle_session_stop(&serde_json::json!({ "sessionId": release_sid }))
                    .await
            } else {
                release_server
                    .handle_session_close(&serde_json::json!({ "sessionId": release_sid }))
                    .await
            }
        });

        tokio::time::timeout(Duration::from_secs(5), barrier.wait())
            .await
            .expect("close/stop must reach the claim-release pause");

        let load_server = Arc::clone(&owner);
        let load_sid = session_id.clone();
        let load_cwd = cwd.path().to_string_lossy().to_string();
        let load = zeroclaw_spawn::spawn!(async move {
            load_server
                .handle_session_load(&serde_json::json!({
                    "sessionId": load_sid,
                    "cwd": load_cwd
                }))
                .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        tokio::time::timeout(Duration::from_secs(5), barrier.wait())
            .await
            .expect("close/stop must resume after the claim-release pause");
        release
            .await
            .unwrap()
            .expect("close/stop must succeed after the claim-release pause");
        tokio::time::timeout(Duration::from_secs(5), load)
            .await
            .expect("same-connection restore must finish after close/stop releases the gate")
            .unwrap()
            .expect("same-connection restore must succeed after close/stop");

        let err = other
            .handle_session_load(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect_err("another connection must not restore a session the owner just reloaded");
        assert_eq!(err.code, INVALID_PARAMS);
        assert!(
            err.message.contains("already active"),
            "cross-connection restore must still see the reloaded owner claim: {}",
            err.message
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_releases_claim_before_same_connection_restore_can_reuse_it() {
        assert_same_connection_restore_keeps_claim_after_release(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_releases_claim_before_same_connection_restore_can_reuse_it() {
        assert_same_connection_restore_keeps_claim_after_release(true).await;
    }

    #[test]
    fn cancelled_turn_transcript_preserves_model_authored_interruption_marker() {
        let marker = zeroclaw_runtime::i18n::get_required_cli_string("turn-interrupted-by-user");
        for authored in [marker.clone(), format!("partial answer\n\n{marker}")] {
            let transcript = AcpServer::cancelled_turn_transcript(vec![ConversationMessage::Chat(
                ChatMessage::assistant(&authored),
            )]);
            let (stored, seed, _) = AcpServer::sanitize_restored_history(transcript);
            assert!(AcpServer::is_cancellation_event(stored.last().unwrap()));
            assert!(
                matches!(seed.as_slice(), [(ConversationMessage::Chat(chat), 0)] if chat.content == authored)
            );
        }
    }

    #[tokio::test]
    async fn prompt_aborts_when_session_replaced_before_acquiring_the_gate() {
        use std::sync::Arc as StdArc;

        let cwd = tempfile::tempdir().unwrap();
        let store = StdArc::new(
            zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap(),
        );
        let server = StdArc::new(AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            StdArc::clone(&store),
        ));

        let new_session = |alias: &str| {
            let server = StdArc::clone(&server);
            let cwd = cwd.path().to_string_lossy().to_string();
            let alias = alias.to_string();
            async move {
                server
                    .handle_session_new(&serde_json::json!({ "cwd": cwd, "agentAlias": alias }))
                    .await
                    .expect("session/new must succeed")["sessionId"]
                    .as_str()
                    .unwrap()
                    .to_string()
            }
        };

        let s1 = new_session("test-agent").await;
        // A second session provides a genuinely different Arc to install as the replacement.
        let s2 = new_session("test-agent").await;
        let arc2 = server
            .sessions
            .lock()
            .await
            .get(&s2)
            .cloned()
            .expect("s2 must be active");

        let before = store
            .load_session(&s1)
            .unwrap()
            .expect("s1 record exists")
            .messages
            .len();

        // Hold the finalization gate so the prompt parks right after admission
        // (session clone + cancel-token registration) and before it can run.
        let gate = server.session_gate(&s1);
        let guard = gate.lock().await;

        let prompt_server = StdArc::clone(&server);
        let prompt_sid = s1.clone();
        let prompt = zeroclaw_spawn::spawn!(async move {
            prompt_server
                .handle_session_prompt(
                    &serde_json::json!({ "sessionId": prompt_sid, "prompt": "hi" }),
                    &serde_json::json!(1),
                )
                .await
        });

        // Wait until the prompt has been admitted (token registered) and is now
        // parked on the gate we hold.
        loop {
            let admitted = server
                .cancel_tokens
                .lock()
                .expect("cancel_tokens lock")
                .contains_key(&s1);
            if admitted {
                break;
            }
            tokio::task::yield_now().await;
        }

        // Simulate a `session/load` replacement: swap the live map entry for a
        // different session generation while the prompt is parked on the gate.
        server
            .sessions
            .lock()
            .await
            .insert(s1.clone(), StdArc::clone(&arc2));

        // Release the gate; the parked prompt must revalidate its captured
        // generation and abort rather than run on the superseded session.
        drop(guard);

        let result = prompt.await.expect("prompt task joins");
        assert!(
            result.is_err(),
            "prompt must abort when its session was replaced under the gate"
        );

        // The superseded generation never ran, so no terminal transcript was appended.
        let after = store
            .load_session(&s1)
            .unwrap()
            .expect("s1 record exists")
            .messages
            .len();
        assert_eq!(
            after, before,
            "an aborted prompt must not append onto the replaced session"
        );
    }

    #[tokio::test]
    async fn restored_cancelled_turn_replays_client_cancel_and_hides_marker_from_provider() {
        use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage};

        let interrupted =
            zeroclaw_runtime::i18n::get_required_cli_string("turn-interrupted-by-user");
        let client_cancel =
            zeroclaw_runtime::i18n::get_required_cli_string("turn-cancelled-client-rpc");

        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-cancelled-turn";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        store
            .append_turn(
                session_id,
                &AcpServer::cancelled_turn_transcript(vec![ConversationMessage::Chat(
                    ChatMessage::user("summarize the repo"),
                )]),
            )
            .unwrap();

        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));
        server
            .handle_session_load(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect("cancelled transcript must reload");

        let mut notifications = Vec::new();
        while let Ok(message) = writer_rx.try_recv() {
            notifications.push(serde_json::from_str::<serde_json::Value>(&message).unwrap());
        }
        // The cancellation replays as the live client-cancel tool_call update...
        assert!(
            notifications.iter().any(|n| {
                n["params"]["update"]["sessionUpdate"] == "tool_call"
                    && n["params"]["update"]["name"] == "turn-cancelled"
            }),
            "load must replay the client-cancel update: {notifications:?}"
        );
        // ...never as a verbatim assistant interruption message.
        assert!(
            !notifications.iter().any(|n| {
                let text = &n["params"]["update"]["content"]["text"];
                text == &serde_json::Value::String(interrupted.clone())
            }),
            "the generic interruption marker must not replay as an assistant message: {notifications:?}"
        );

        // The next prompt must not carry any transport marker or the sentinel
        // into provider history.
        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let session = server
            .sessions
            .lock()
            .await
            .get(session_id)
            .cloned()
            .expect("loaded session must be active");
        session
            .session
            .lock()
            .await
            .agent
            .set_model_provider(Box::new(RecordingNativeProvider {
                requests: Arc::clone(&requests),
            }));

        server
            .handle_session_prompt(
                &serde_json::json!({ "sessionId": session_id, "prompt": "now continue" }),
                &serde_json::json!(2),
            )
            .await
            .expect("the next prompt must reach the provider");

        let requests = requests.lock();
        assert_eq!(requests.len(), 1, "expected exactly one provider request");
        for message in &requests[0] {
            assert!(
                !message.content.contains(&interrupted)
                    && !message.content.contains(&client_cancel)
                    && !message.content.contains("turn-cancelled"),
                "provider history leaked a cancellation marker/sentinel: {message:?}"
            );
        }
        assert!(
            requests[0]
                .iter()
                .any(|m| m.role == "user" && m.content.contains("summarize the repo")),
            "the pre-cancellation transcript must survive for the provider"
        );
    }

    #[tokio::test]
    async fn close_waits_for_terminal_persistence_before_returning() {
        use std::sync::Arc as StdArc;

        use tokio::sync::Notify;

        // A provider that parks inside `chat` — while parked, the turn task holds
        // the session lock, so a racing `session/close` cannot proceed and the
        // terminal transcript is not yet committed.
        struct BarrierProvider {
            entered: StdArc<Notify>,
            release: StdArc<Notify>,
        }

        impl zeroclaw_api::attribution::Attributable for BarrierProvider {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Provider(
                    zeroclaw_api::attribution::ProviderKind::Model(
                        zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "BarrierProvider"
            }
        }

        #[async_trait::async_trait]
        impl zeroclaw_api::model_provider::ModelProvider for BarrierProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                Ok("done".to_string())
            }

            async fn chat(
                &self,
                _request: zeroclaw_api::model_provider::ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<zeroclaw_api::model_provider::ChatResponse> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(zeroclaw_api::model_provider::ChatResponse {
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                })
            }
        }

        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let server = Arc::new(AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));
        let session_id = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        let entered = StdArc::new(Notify::new());
        let release = StdArc::new(Notify::new());
        {
            let session = server
                .sessions
                .lock()
                .await
                .get(&session_id)
                .cloned()
                .expect("new session must be active");
            session
                .session
                .lock()
                .await
                .agent
                .set_model_provider(Box::new(BarrierProvider {
                    entered: StdArc::clone(&entered),
                    release: StdArc::clone(&release),
                }));
        }

        let messages_before = store
            .load_session(&session_id)
            .unwrap()
            .expect("session record exists")
            .messages
            .len();

        let prompt_server = Arc::clone(&server);
        let prompt_sid = session_id.clone();
        let prompt = zeroclaw_spawn::spawn!(async move {
            prompt_server
                .handle_session_prompt(
                    &serde_json::json!({ "sessionId": prompt_sid, "prompt": "hi" }),
                    &serde_json::json!(1),
                )
                .await
        });

        // Turn is now parked inside the provider, holding the session lock.
        entered.notified().await;

        // session/close cancels the in-flight turn and then waits on the session
        // lock. The turn task persists its terminal (cancelled) transcript while
        // still holding that lock. Keep the provider parked so the test
        // requires close to cancel the turn and wait for it to settle.
        tokio::time::timeout(
            Duration::from_secs(3),
            server.handle_session_close(&serde_json::json!({ "sessionId": session_id })),
        )
        .await
        .expect("close must cancel the parked provider")
        .expect("close resolves");

        // Before this fix persistence ran after the lock was released, so close
        // could return first and expose the session for reload with stale rows.
        assert!(
            store
                .load_session(&session_id)
                .unwrap()
                .expect("session record exists")
                .messages
                .len()
                > messages_before,
            "close returned before the terminal transcript was committed"
        );
        let terminal = prompt.await.unwrap().expect("prompt turn resolves");
        assert_eq!(terminal["stopReason"], "cancelled");
        assert_eq!(terminal["_meta"]["zeroclaw"]["transcriptPersisted"], true);
    }

    #[tokio::test]
    async fn close_then_immediate_load_waits_for_terminal_persistence() {
        use std::sync::Arc as StdArc;

        use tokio::sync::Notify;

        // A provider that parks inside `chat` so the prompt turn stays in flight
        // (holding both the session lock and the per-session finalization gate).
        struct BarrierProvider {
            entered: StdArc<Notify>,
            release: StdArc<Notify>,
        }
        impl zeroclaw_api::attribution::Attributable for BarrierProvider {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Provider(
                    zeroclaw_api::attribution::ProviderKind::Model(
                        zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "BarrierProvider"
            }
        }
        #[async_trait::async_trait]
        impl zeroclaw_api::model_provider::ModelProvider for BarrierProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                Ok("done".to_string())
            }
            async fn chat(
                &self,
                _request: zeroclaw_api::model_provider::ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<zeroclaw_api::model_provider::ChatResponse> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(zeroclaw_api::model_provider::ChatResponse {
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                })
            }
        }

        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let server = Arc::new(AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));
        let session_id = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        let entered = StdArc::new(Notify::new());
        let release = StdArc::new(Notify::new());
        {
            let session = server
                .sessions
                .lock()
                .await
                .get(&session_id)
                .cloned()
                .expect("new session must be active");
            session
                .session
                .lock()
                .await
                .agent
                .set_model_provider(Box::new(BarrierProvider {
                    entered: StdArc::clone(&entered),
                    release: StdArc::clone(&release),
                }));
        }

        let before = store
            .load_session(&session_id)
            .unwrap()
            .expect("session record exists")
            .messages
            .len();

        // Prompt is parked in the provider, holding the session lock + the gate.
        let prompt_server = Arc::clone(&server);
        let prompt_sid = session_id.clone();
        let prompt = zeroclaw_spawn::spawn!(async move {
            prompt_server
                .handle_session_prompt(
                    &serde_json::json!({ "sessionId": prompt_sid, "prompt": "hi" }),
                    &serde_json::json!(1),
                )
                .await
        });
        entered.notified().await;

        // A `session/load` spawned while the prompt is in flight must block on the
        // finalization gate — it cannot reach the store read. (The prompt is still
        // parked here; nothing has cancelled it yet.)
        let load_server = Arc::clone(&server);
        let load_sid = session_id.clone();
        let mut load = zeroclaw_spawn::spawn!(async move {
            load_server
                .handle_session_load(&serde_json::json!({ "sessionId": load_sid }))
                .await
        });
        tokio::time::timeout(std::time::Duration::from_millis(150), &mut load)
            .await
            .expect_err("load must block on the finalization gate while the prompt is in flight");

        // Close participates in the same lifecycle guard: it cannot remove the
        // map entry while the prompt holds the gate, so the prompt terminalizes
        // (committing its transcript) before close proceeds. Deterministic order:
        // release the parked turn, let it finish, then close, then load.
        release.notify_one();
        prompt.await.unwrap().expect("prompt resolves");

        // The racing load wakes after the prompt released the gate, but the
        // session is still active (close has not run yet), so it is correctly
        // rejected instead of seeding a replacement underneath it.
        let racing_load = load
            .await
            .unwrap()
            .expect_err("a load racing an active session must be rejected");
        assert_eq!(racing_load.code, INVALID_PARAMS, "already-active rejection");

        // Close removes the entry only after the prompt's terminal transcript
        // is committed.
        server
            .handle_session_close(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect("close resolves");

        // An immediate load after close reads the committed rows.
        server
            .handle_session_load(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect("load resolves against committed rows");

        assert!(
            store
                .load_session(&session_id)
                .unwrap()
                .expect("session record exists")
                .messages
                .len()
                > before,
            "the terminal transcript must be committed before the load reads the store"
        );
    }

    #[tokio::test]
    async fn close_during_admitted_prompt_waits_for_terminal_persistence() {
        use std::sync::Arc as StdArc;

        // The scheduling window the lock-await cannot cover: `session/prompt`
        // has validated and spawned its turn task, but that task has not yet
        // been polled, so the session mutex is still free. The test holds the
        // session lock to park the spawned task there, closes while the prompt
        // holds the finalization gate, and then releases the lock. Close must
        // not return before the admitted prompt's terminal (cancelled)
        // transcript is committed, and nothing may append after it returns.
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let server = Arc::new(AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));
        let session_id = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        // Records any provider call; the cancelled turn must abort at the
        // tool loop's first cancellation check, before the provider is reached.
        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        {
            let session = server
                .sessions
                .lock()
                .await
                .get(&session_id)
                .cloned()
                .expect("new session must be active");
            session
                .session
                .lock()
                .await
                .agent
                .set_model_provider(Box::new(RecordingNativeProvider {
                    requests: Arc::clone(&requests),
                }));
        }

        let before = store
            .load_session(&session_id)
            .unwrap()
            .expect("session record exists")
            .messages
            .len();

        // Hold the session lock so the spawned turn task parks before its
        // first poll of the agent — the post-validation/pre-lock window.
        let session_arc = server
            .sessions
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .expect("session must be active");
        let session_guard = session_arc.session.lock().await;

        let prompt_server = StdArc::clone(&server);
        let prompt_sid = session_id.clone();
        let prompt = zeroclaw_spawn::spawn!(async move {
            prompt_server
                .handle_session_prompt(
                    &serde_json::json!({ "sessionId": prompt_sid, "prompt": "hi" }),
                    &serde_json::json!(1),
                )
                .await
        });

        // Deterministic barrier: wait until the prompt holds the finalization
        // gate (past admission and generation revalidation). Close cannot
        // remove the map entry while the gate is held, so from here on the
        // prompt's terminalization is ordered before close returns. Drop our
        // probe clone so it cannot hold the gate entry alive at reclaim time.
        let gate = server.session_gate(&session_id);
        loop {
            if gate.try_lock().is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
        drop(gate);

        // Close while the turn task is spawned-but-not-yet-locked. It cancels
        // the token and then parks on the gate the prompt holds.
        let close_server = StdArc::clone(&server);
        let close_sid = session_id.clone();
        let close = zeroclaw_spawn::spawn!(async move {
            close_server
                .handle_session_close(&serde_json::json!({ "sessionId": close_sid }))
                .await
        });

        // Release the lock: the task runs with the token already cancelled,
        // aborts at the first cancellation check, and persists its terminal
        // transcript while the prompt still holds the gate.
        drop(session_guard);

        close.await.unwrap().expect("close resolves");

        let after_close = store
            .load_session(&session_id)
            .unwrap()
            .expect("session record exists")
            .messages
            .len();
        assert!(
            after_close > before,
            "close returned before the admitted prompt's terminal outcome was persisted"
        );

        // The turn aborted before dispatching anything to the provider.
        assert!(
            requests.lock().is_empty(),
            "a turn cancelled in the admitted window must not reach the provider"
        );

        // And nothing appends after close has returned.
        prompt.await.unwrap().expect("prompt resolves as cancelled");
        let after_join = store
            .load_session(&session_id)
            .unwrap()
            .expect("session record exists")
            .messages
            .len();
        assert_eq!(
            after_join, after_close,
            "no terminal append may occur after close/stop returns"
        );

        // The gate was reclaimed once the last borrower left.
        assert!(
            server.session_gates.lock().unwrap().is_empty(),
            "close must reclaim the finalization gate"
        );
    }

    #[tokio::test]
    async fn stop_during_admitted_prompt_waits_for_terminal_persistence() {
        use std::sync::Arc as StdArc;

        // Same scheduling window as the close variant, for `session/stop`.
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let server = Arc::new(AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));
        let session_id = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed")["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        let before = store
            .load_session(&session_id)
            .unwrap()
            .expect("session record exists")
            .messages
            .len();

        let session_arc = server
            .sessions
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .expect("session must be active");
        let session_guard = session_arc.session.lock().await;

        let prompt_server = StdArc::clone(&server);
        let prompt_sid = session_id.clone();
        let prompt = zeroclaw_spawn::spawn!(async move {
            prompt_server
                .handle_session_prompt(
                    &serde_json::json!({ "sessionId": prompt_sid, "prompt": "hi" }),
                    &serde_json::json!(1),
                )
                .await
        });

        let gate = server.session_gate(&session_id);
        loop {
            if gate.try_lock().is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
        drop(gate);

        let stop_server = StdArc::clone(&server);
        let stop_sid = session_id.clone();
        let stop = zeroclaw_spawn::spawn!(async move {
            stop_server
                .handle_session_stop(&serde_json::json!({ "sessionId": stop_sid }))
                .await
        });

        drop(session_guard);

        stop.await.unwrap().expect("stop resolves");

        let after_stop = store
            .load_session(&session_id)
            .unwrap()
            .expect("session record exists")
            .messages
            .len();
        assert!(
            after_stop > before,
            "stop returned before the admitted prompt's terminal outcome was persisted"
        );

        prompt.await.unwrap().expect("prompt resolves as cancelled");
        let after_join = store
            .load_session(&session_id)
            .unwrap()
            .expect("session record exists")
            .messages
            .len();
        assert_eq!(
            after_join, after_stop,
            "no terminal append may occur after stop returns"
        );
        assert!(
            server.session_gates.lock().unwrap().is_empty(),
            "stop must reclaim the finalization gate"
        );
    }

    #[tokio::test]
    async fn rejected_prompt_leaves_stored_messages_unchanged() {
        // A blank/whitespace prompt clears `parse_prompt` (it is a non-empty
        // JSON string) but `turn_streamed_with_steering_state` rejects it
        // before any provider work, returning `StreamedTurnError` with an empty
        // `new_messages`. This drives the real failed-turn branch in
        // `handle_session_prompt` — no mock provider needed — and must NOT
        // append an assistant-only `turn-failed` marker, otherwise repeating an
        // invalid request would pollute `session/load`.
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let server = Arc::new(AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));

        let new_result = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("session/new must succeed");
        let session_id = new_result["sessionId"].as_str().unwrap().to_string();

        let before = store
            .load_session(&session_id)
            .unwrap()
            .expect("session record must exist after session/new")
            .messages;

        let err = server
            .handle_session_prompt(
                &serde_json::json!({
                    "sessionId": session_id.clone(),
                    "prompt": "   "
                }),
                &serde_json::json!(1),
            )
            .await
            .expect_err("a blank turn must surface an RPC error");
        assert_eq!(err.code, INTERNAL_ERROR);

        let after = store
            .load_session(&session_id)
            .unwrap()
            .expect("session record must still exist")
            .messages;
        assert_eq!(
            before.len(),
            after.len(),
            "a rejected blank turn must not persist any messages: {after:?}"
        );
    }

    #[tokio::test]
    async fn session_load_returns_not_found_for_unknown_id() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let (writer_tx, _rx) = tokio::sync::mpsc::channel::<String>(8);
        let server = AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
            store,
        );

        let err = server
            .handle_session_load(&serde_json::json!({ "sessionId": "ghost" }))
            .await
            .expect_err("unknown session must fail");

        assert_eq!(err.code, SESSION_NOT_FOUND);
    }

    #[tokio::test]
    async fn session_load_rejects_already_active_session() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let (writer_tx, _rx) = tokio::sync::mpsc::channel::<String>(8);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));

        // Create and load the session once to put it in memory
        let session_id = "sess-already-active";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        server
            .handle_session_load(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .unwrap();

        // Second load must be rejected
        let err = server
            .handle_session_load(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect_err("session/load for active session must fail");

        assert_eq!(err.code, INVALID_PARAMS);
    }

    fn make_cross_agent_restore_config(cwd: &std::path::Path, mock_uri: String) -> Config {
        let mut cfg = make_mcp_granting_test_config(cwd, mock_uri);
        // ACP default agent: no bundle, MCP off.
        {
            let ta = cfg.agents.get_mut("test-agent").expect("test-agent exists");
            ta.mcp_bundles = vec![];
            ta.acp_enable_mcp = false;
        }
        // Session owner: granted the bundle and opted into ACP MCP.
        cfg.agents.insert(
            "finance".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: "anthropic.default".into(),
                risk_profile: "default".into(),
                runtime_profile: "default".into(),
                mcp_bundles: vec!["b1".into()],
                acp_enable_mcp: true,
                ..Default::default()
            },
        );
        cfg.acp.default_agent = Some("test-agent".to_string());
        cfg
    }

    #[tokio::test]
    async fn session_load_restores_owning_agent_and_its_mcp_optin() {
        let cwd = tempfile::tempdir().unwrap();
        let mcp = start_mock_mcp_http_server("records.list").await;
        let config = make_cross_agent_restore_config(cwd.path(), mcp.uri());

        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-cross-agent-load";
        store
            .create_session(session_id, "finance", &cwd.path().to_string_lossy(), None)
            .unwrap();

        let (writer_tx, _rx) = tokio::sync::mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            config,
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));

        server
            .handle_session_load(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/load must succeed");

        let requests = mcp
            .received_requests()
            .await
            .expect("mock records requests");
        assert!(
            requests.iter().any(|r| std::str::from_utf8(&r.body)
                .map(|b| b.contains("tools/list"))
                .unwrap_or(false)),
            "restored session must rebuild from its owning agent `finance` (acp_enable_mcp=true) \
             and load its MCP bundles, not the ACP default `test-agent`; got {} request(s)",
            requests.len()
        );
    }

    #[tokio::test]
    async fn session_resume_restores_owning_agent_and_its_mcp_optin() {
        let cwd = tempfile::tempdir().unwrap();
        let mcp = start_mock_mcp_http_server("records.list").await;
        let config = make_cross_agent_restore_config(cwd.path(), mcp.uri());

        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let session_id = "sess-cross-agent-resume";
        store
            .create_session(session_id, "finance", &cwd.path().to_string_lossy(), None)
            .unwrap();

        let (writer_tx, _rx) = tokio::sync::mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            config,
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));

        server
            .handle_session_resume(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/resume must succeed");

        let requests = mcp
            .received_requests()
            .await
            .expect("mock records requests");
        assert!(
            requests.iter().any(|r| std::str::from_utf8(&r.body)
                .map(|b| b.contains("tools/list"))
                .unwrap_or(false)),
            "resumed session must rebuild from its owning agent `finance` (acp_enable_mcp=true) \
             and load its MCP bundles, not the ACP default `test-agent`; got {} request(s)",
            requests.len()
        );
    }

    #[test]
    fn turn_cancelled_notification_is_styled_tool_call() {
        let note = AcpServer::turn_cancelled_notification("sess-c");
        let update = &note.params["update"];
        assert_eq!(update["sessionUpdate"], "tool_call");
        assert_eq!(update["name"], "turn-cancelled");
        assert_eq!(update["status"], "completed");
        assert!(
            update["content"][0]["content"]["text"]
                .as_str()
                .is_some_and(|t| !t.is_empty())
        );
    }

    #[tokio::test]
    async fn session_resume_restores_without_replay() {
        use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage};
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());

        let session_id = "sess-resume-test";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        store
            .append_turn(
                session_id,
                &[ConversationMessage::Chat(ChatMessage::user("hello"))],
            )
            .unwrap();

        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));

        let result = server
            .handle_session_resume(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/resume must succeed");

        // Result is empty object
        assert_eq!(result, serde_json::json!({}));

        // Session must be in memory
        assert!(server.sessions.lock().await.contains_key(session_id));

        // A resume with no stored plan must not emit notifications (transcript
        // is seeded into the agent, not replayed to the client as updates).
        assert!(
            writer_rx.try_recv().is_err(),
            "session/resume with no plan must not emit session/update notifications"
        );
    }

    #[tokio::test]
    async fn session_resume_replays_stored_plan() {
        use zeroclaw_api::plan::{PlanEntry, PlanPriority, PlanStatus};
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());

        let session_id = "sess-resume-plan";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        // A durable plan exists from a prior turn.
        store
            .set_plan(
                session_id,
                &[PlanEntry {
                    content: "Resume me".to_string(),
                    status: PlanStatus::InProgress,
                    priority: PlanPriority::High,
                    active_form: Some("Resuming".to_string()),
                }],
            )
            .unwrap();

        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));

        server
            .handle_session_resume(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/resume must succeed");

        // The stored plan must be replayed as a native ACP `plan` update.
        let raw = writer_rx
            .try_recv()
            .expect("resume must emit a plan session/update");
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["method"], "session/update");
        assert_eq!(v["params"]["update"]["sessionUpdate"], "plan");
        assert_eq!(v["params"]["update"]["entries"][0]["content"], "Resume me");
        assert_eq!(v["params"]["update"]["entries"][0]["status"], "in_progress");
    }

    #[tokio::test]
    async fn session_resume_reports_plan_load_failure() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());

        let session_id = "sess-resume-plan-load-fails";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        let db_path = cwd.path().join("sessions/acp-sessions.db");
        let second = rusqlite::Connection::open(&db_path).unwrap();
        second
            .execute_batch("ALTER TABLE acp_sessions RENAME COLUMN plan_json TO plan_json_broken;")
            .unwrap();

        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));

        server
            .handle_session_resume(&serde_json::json!({
                "sessionId": session_id,
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/resume remains best-effort for plan restore");

        let raw = writer_rx
            .try_recv()
            .expect("resume must report plan storage status");
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["method"], "_zeroclaw/plan_persistence");
        assert_eq!(v["params"]["sessionId"], session_id);
        assert_eq!(v["params"]["operation"], "load");
        assert_eq!(v["params"]["status"], "unavailable");
    }

    #[tokio::test]
    async fn plan_write_failure_reports_status_and_later_write_recovers() {
        use zeroclaw_api::plan::{PlanEntry, PlanPriority, PlanStatus};
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());

        let session_id = "sess-plan-write-recovers";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();
        let db_path = cwd.path().join("sessions/acp-sessions.db");
        let second = rusqlite::Connection::open(&db_path).unwrap();
        second
            .execute_batch("ALTER TABLE acp_sessions RENAME COLUMN plan_json TO plan_json_broken;")
            .unwrap();

        let entries = vec![PlanEntry {
            content: "Recover on next refresh".to_string(),
            status: PlanStatus::InProgress,
            priority: PlanPriority::High,
            active_form: None,
        }];
        let failure =
            write_plan_to_acp_store(Arc::clone(&store), session_id.to_string(), entries.clone())
                .await
                .expect_err("missing plan_json should make the durable write observable");
        assert_eq!(failure.operation, PlanPersistenceOperation::Write);

        let notification = plan_persistence_notification(session_id, failure.operation);
        assert_eq!(notification.method, "_zeroclaw/plan_persistence");
        assert_eq!(notification.params["operation"], "write");
        assert_eq!(notification.params["status"], "unavailable");

        second
            .execute_batch("ALTER TABLE acp_sessions RENAME COLUMN plan_json_broken TO plan_json;")
            .unwrap();
        write_plan_to_acp_store(Arc::clone(&store), session_id.to_string(), entries.clone())
            .await
            .expect("later TodoWrite refresh should persist once storage recovers");
        assert_eq!(store.get_plan(session_id).unwrap(), entries);
    }

    #[tokio::test]
    async fn plan_write_failure_notifications_dedup_and_reset_after_recovery() {
        use zeroclaw_api::plan::{PlanEntry, PlanPriority, PlanStatus};
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<String>(64);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));

        let new_result = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/new must succeed");
        let session_id = new_result["sessionId"].as_str().unwrap().to_string();
        let session_arc = {
            let sessions = server.sessions.lock().await;
            Arc::clone(sessions.get(&session_id).unwrap())
        };

        let db_path = cwd.path().join("sessions/acp-sessions.db");
        let second = rusqlite::Connection::open(&db_path).unwrap();
        second
            .execute_batch("ALTER TABLE acp_sessions RENAME COLUMN plan_json TO plan_json_broken;")
            .unwrap();

        let make_plan = |content: &str| {
            vec![PlanEntry {
                content: content.to_string(),
                status: PlanStatus::InProgress,
                priority: PlanPriority::High,
                active_form: None,
            }]
        };

        // First write failure emits one notification.
        server
            .persist_turn_plan(&session_id, &session_arc, make_plan("step 1"))
            .await;
        let raw = writer_rx
            .try_recv()
            .expect("first write failure must emit notification");
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["method"], "_zeroclaw/plan_persistence");
        assert_eq!(v["params"]["sessionId"], session_id);
        assert_eq!(v["params"]["operation"], "write");
        assert_eq!(v["params"]["status"], "unavailable");

        // Second consecutive write failure is deduplicated.
        server
            .persist_turn_plan(&session_id, &session_arc, make_plan("step 2"))
            .await;
        assert!(
            writer_rx.try_recv().is_err(),
            "consecutive write failures must not repeat the notice"
        );

        // Storage recovers: write succeeds, emits nothing, and resets dedup state.
        second
            .execute_batch("ALTER TABLE acp_sessions RENAME COLUMN plan_json_broken TO plan_json;")
            .unwrap();
        let recovered = make_plan("recovered");
        server
            .persist_turn_plan(&session_id, &session_arc, recovered.clone())
            .await;
        assert!(writer_rx.try_recv().is_err());
        assert_eq!(store.get_plan(&session_id).unwrap(), recovered);

        // Storage breaks again: failure notifies once more, then deduplicates again.
        second
            .execute_batch("ALTER TABLE acp_sessions RENAME COLUMN plan_json TO plan_json_broken;")
            .unwrap();
        server
            .persist_turn_plan(&session_id, &session_arc, make_plan("broken again"))
            .await;
        let raw = writer_rx
            .try_recv()
            .expect("failure after recovery must emit notification again");
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["method"], "_zeroclaw/plan_persistence");
        assert_eq!(v["params"]["operation"], "write");
        assert_eq!(v["params"]["status"], "unavailable");

        server
            .persist_turn_plan(&session_id, &session_arc, make_plan("still broken"))
            .await;
        assert!(
            writer_rx.try_recv().is_err(),
            "consecutive failure after re-break must be deduplicated"
        );
    }

    #[tokio::test]
    async fn session_close_releases_memory_but_keeps_store_record() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let server = Arc::new(AcpServer::new_with_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            Arc::clone(&store),
        ));

        let new_result = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/new must succeed");
        let session_id = new_result["sessionId"].as_str().unwrap().to_string();

        assert!(server.sessions.lock().await.contains_key(&session_id));

        let result = server
            .handle_session_close(&serde_json::json!({ "sessionId": &session_id }))
            .await
            .expect("session/close must succeed");

        assert_eq!(result, serde_json::json!({}));

        // Session gone from in-memory map
        assert!(!server.sessions.lock().await.contains_key(&session_id));

        // Session record still on disk
        let data = store.load_session(&session_id).unwrap();
        assert!(
            data.is_some(),
            "session/close must not delete the DB record"
        );
    }

    #[tokio::test]
    async fn session_close_returns_not_found_for_unknown_session() {
        let cwd = tempfile::tempdir().unwrap();
        let server = AcpServer::new(make_test_config(cwd.path()), AcpServerConfig::default());

        let err = server
            .handle_session_close(&serde_json::json!({ "sessionId": "ghost" }))
            .await
            .expect_err("unknown session must fail");

        assert_eq!(err.code, SESSION_NOT_FOUND);
    }

    #[tokio::test]
    async fn session_new_respects_max_sessions() {
        let cwd = tempfile::tempdir().unwrap();
        let server = Arc::new(AcpServer::new(
            make_test_config(cwd.path()),
            AcpServerConfig {
                max_sessions: 1,
                ..AcpServerConfig::default()
            },
        ));

        server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect("first session/new must succeed under the limit");

        let err = server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy(),
                "agentAlias": "test-agent"
            }))
            .await
            .expect_err("second session/new must fail at max_sessions");

        assert_eq!(
            err.code, SESSION_LIMIT_REACHED,
            "expected SESSION_LIMIT_REACHED, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn session_load_respects_max_sessions() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());

        // Pre-create a stored session that we'll attempt to load
        let stored_id = "sess-load-limit-test";
        store
            .create_session(stored_id, "test-agent", &cwd.path().to_string_lossy(), None)
            .unwrap();

        let (writer_tx, _rx) = tokio::sync::mpsc::channel::<String>(8);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig {
                max_sessions: 1,
                ..AcpServerConfig::default()
            },
            writer_tx,
            Arc::clone(&store),
        ));

        // Fill the one available slot via session/new
        server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/new must succeed when under limit");

        // Now session/load for the stored session must fail with SESSION_LIMIT_REACHED
        let err = server
            .handle_session_load(&serde_json::json!({ "sessionId": stored_id }))
            .await
            .expect_err("session/load must fail when max_sessions reached");

        assert_eq!(
            err.code, SESSION_LIMIT_REACHED,
            "expected SESSION_LIMIT_REACHED, got: {:?}",
            err
        );
    }

    #[tokio::test]
    async fn session_resume_respects_max_sessions() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());

        // Pre-create a stored session that we'll attempt to resume
        let stored_id = "sess-resume-limit-test";
        store
            .create_session(stored_id, "test-agent", &cwd.path().to_string_lossy(), None)
            .unwrap();

        let (writer_tx, _rx) = tokio::sync::mpsc::channel::<String>(8);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig {
                max_sessions: 1,
                ..AcpServerConfig::default()
            },
            writer_tx,
            Arc::clone(&store),
        ));

        // Fill the one available slot via session/new
        server
            .handle_session_new(&serde_json::json!({
                "cwd": cwd.path().to_string_lossy()
            }))
            .await
            .expect("session/new must succeed when under limit");

        // Now session/resume for the stored session must fail with SESSION_LIMIT_REACHED
        let err = server
            .handle_session_resume(&serde_json::json!({ "sessionId": stored_id }))
            .await
            .expect_err("session/resume must fail when max_sessions reached");

        assert_eq!(
            err.code, SESSION_LIMIT_REACHED,
            "expected SESSION_LIMIT_REACHED, got: {:?}",
            err
        );
    }

    #[tokio::test]
    async fn session_load_releases_reservation_on_store_error() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());

        let session_id = "sess-load-store-err";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();

        // Drop the schema via a second connection to force a "no such table"
        // error on the store's next query_row call.
        let db_path = cwd.path().join("sessions/acp-sessions.db");
        {
            let second =
                rusqlite::Connection::open(&db_path).expect("second conn must open same db");
            second
                .execute_batch(
                    "DROP TABLE IF EXISTS acp_messages; DROP TABLE IF EXISTS acp_sessions;",
                )
                .expect("schema drop must succeed on second conn");
        }

        let (writer_tx, _rx) = tokio::sync::mpsc::channel::<String>(8);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));

        // First call: must fail with INTERNAL_ERROR (SQLite "no such table").
        let first_err = server
            .handle_session_load(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect_err("session/load must fail when store returns Err");
        assert_eq!(
            first_err.code, INTERNAL_ERROR,
            "expected INTERNAL_ERROR from store failure, got: {:?}",
            first_err
        );

        // Second call for the same session: must also fail with INTERNAL_ERROR,
        // NOT with INVALID_PARAMS ("already active"). A leaked reservation would
        // cause INVALID_PARAMS, proving the slot was never released.
        let second_err = server
            .handle_session_load(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect_err("second session/load must also fail");
        assert_eq!(
            second_err.code, INTERNAL_ERROR,
            "second load must fail with INTERNAL_ERROR, not INVALID_PARAMS (leaked slot); got: {:?}",
            second_err
        );
    }

    #[tokio::test]
    async fn session_resume_releases_reservation_on_store_error() {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());

        let session_id = "sess-resume-store-err";
        store
            .create_session(
                session_id,
                "test-agent",
                &cwd.path().to_string_lossy(),
                None,
            )
            .unwrap();

        let db_path = cwd.path().join("sessions/acp-sessions.db");
        {
            let second =
                rusqlite::Connection::open(&db_path).expect("second conn must open same db");
            second
                .execute_batch(
                    "DROP TABLE IF EXISTS acp_messages; DROP TABLE IF EXISTS acp_sessions;",
                )
                .expect("schema drop must succeed on second conn");
        }

        let (writer_tx, _rx) = tokio::sync::mpsc::channel::<String>(8);
        let server = Arc::new(AcpServer::new_with_writer_and_store(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        ));

        let first_err = server
            .handle_session_resume(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect_err("session/resume must fail when store returns Err");
        assert_eq!(
            first_err.code, INTERNAL_ERROR,
            "expected INTERNAL_ERROR from store failure, got: {:?}",
            first_err
        );

        let second_err = server
            .handle_session_resume(&serde_json::json!({ "sessionId": session_id }))
            .await
            .expect_err("second session/resume must also fail");
        assert_eq!(
            second_err.code, INTERNAL_ERROR,
            "second resume must fail with INTERNAL_ERROR, not INVALID_PARAMS (leaked slot); got: {:?}",
            second_err
        );
    }

    #[test]
    fn handle_initialize_negotiates_acp_v1() {
        let standalone = AcpServer::new(Config::default(), AcpServerConfig::default());
        let gateway = AcpServer::new(Config::default(), AcpServerConfig::default())
            .with_allow_webchat_policy(true);
        for server in [standalone, gateway] {
            for params in [
                serde_json::json!({}),
                serde_json::json!({ "protocolVersion": 0 }),
                serde_json::json!({ "protocolVersion": 1 }),
                serde_json::json!({ "protocolVersion": 2 }),
            ] {
                let response = server.handle_initialize(&params).unwrap();
                assert_eq!(response["protocolVersion"], ACP_PROTOCOL_VERSION);
            }
        }
    }

    #[test]
    fn session_policy_defaults_closed_for_webchat_and_allows_when_enabled() {
        let standalone = AcpServer::new(Config::default(), AcpServerConfig::default());

        assert_eq!(
            standalone
                .resolve_new_session_policy(&serde_json::json!({}))
                .unwrap(),
            AcpSessionPolicy::default()
        );
        assert_eq!(
            standalone
                .resolve_new_session_policy(&serde_json::json!({
                    "interactionSurface": "untrusted-surface"
                }))
                .unwrap(),
            AcpSessionPolicy::default()
        );
        let denied = standalone
            .resolve_new_session_policy(&serde_json::json!({
                "interactionSurface": "webchat"
            }))
            .expect_err("standalone ACP server must reject webchat policy escalation");
        assert_eq!(denied.code, FORBIDDEN);
        assert_eq!(
            standalone.resolve_restored_session_policy(Some("webchat")),
            AcpSessionPolicy::default(),
            "standalone server must not elevate restored sessions into webchat policy"
        );

        let gateway = AcpServer::new(Config::default(), AcpServerConfig::default())
            .with_allow_webchat_policy(true);
        assert_eq!(
            gateway
                .resolve_new_session_policy(&serde_json::json!({
                    "interactionSurface": "webchat"
                }))
                .unwrap(),
            AcpSessionPolicy::webchat()
        );
        assert_eq!(
            gateway
                .resolve_new_session_policy(&serde_json::json!({
                    "_meta": { "zeroclaw": { "surface": "webchat" } }
                }))
                .unwrap(),
            AcpSessionPolicy::webchat()
        );
        assert_eq!(
            gateway.resolve_restored_session_policy(Some("webchat")),
            AcpSessionPolicy::webchat()
        );
        assert_eq!(
            gateway.resolve_restored_session_policy(None),
            AcpSessionPolicy::default()
        );
    }

    #[tokio::test]
    async fn webchat_session_new_reports_a_persisted_id_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(dir.path()).unwrap());
        let session_id = Uuid::new_v4().to_string();
        store
            .create_session(&session_id, "other-agent", "/original", Some("owner"))
            .unwrap();
        let (writer_tx, _rx) = mpsc::channel(1);
        let server = AcpServer::new_with_writer_and_store(
            make_test_config(dir.path()),
            AcpServerConfig::default(),
            writer_tx,
            Arc::clone(&store),
        )
        .with_allow_webchat_policy(true);

        let error = server
            .handle_session_new(&serde_json::json!({
                "interactionSurface": "webchat",
                "_meta": { "zeroclaw": { "sessionId": session_id } },
            }))
            .await
            .unwrap_err();

        assert_eq!(error.code, INVALID_PARAMS);
        assert_eq!(error.message, "Requested WebChat session ID is unavailable");
        assert!(server.loading_sessions.lock().await.is_empty());
        assert_eq!(
            store
                .load_session(&session_id)
                .unwrap()
                .unwrap()
                .agent_alias,
            "other-agent"
        );
    }

    #[cfg(feature = "channel-webhook")]
    #[tokio::test]
    async fn webchat_session_new_seeds_only_the_agents_bound_channels() {
        use super::super::tests::{CronChannelRegistryRestore, STARTUP_REGISTRY_TEST_LOCK};

        let _serial = STARTUP_REGISTRY_TEST_LOCK.lock().await;
        let previous = super::super::CRON_CHANNEL_REGISTRY
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let _restore = CronChannelRegistryRestore(previous);
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = make_test_config(dir.path());
        cfg.agents.get_mut("test-agent").unwrap().channels = vec!["webhook.sales".into()];
        let mut other = dispatchable_test_agent("anthropic.default");
        other.channels = vec!["webhook.support".into()];
        cfg.agents.insert("other".into(), other);
        for alias in ["sales", "support"] {
            cfg.channels.webhook.insert(
                alias.into(),
                zeroclaw_config::schema::WebhookConfig {
                    enabled: true,
                    ..Default::default()
                },
            );
        }

        let server =
            AcpServer::new(cfg, AcpServerConfig::default()).with_allow_webchat_policy(true);
        for (agent, selected, foreign) in [
            ("test-agent", "webhook.sales", "webhook.support"),
            ("other", "webhook.support", "webhook.sales"),
        ] {
            let created = server
                .handle_session_new(&serde_json::json!({
                    "agentAlias": agent,
                    "interactionSurface": "webchat",
                }))
                .await
                .unwrap();
            let sessions = server.sessions.lock().await;
            let session = sessions
                .get(created["sessionId"].as_str().unwrap())
                .unwrap()
                .session
                .lock()
                .await;
            let channels = session.agent.channel_handles();
            let admitted = channels.get_channel(selected).expect("bound channel");
            assert!(Arc::ptr_eq(
                &admitted,
                &channels.get_channel("webhook").unwrap()
            ));
            assert!(channels.get_channel(foreign).is_none());
        }
    }

    #[tokio::test]
    async fn webchat_session_new_enables_memory_and_persists_surface_while_default_excludes_memory()
    {
        let cwd = tempfile::tempdir().unwrap();
        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(cwd.path()).unwrap());
        let mut cfg = make_test_config(cwd.path());
        cfg.memory.backend = "sqlite".to_string();
        cfg.memory.auto_save = true;

        let (writer_tx, _rx) = tokio::sync::mpsc::channel::<String>(16);
        let server = Arc::new(
            AcpServer::new_with_writer_and_store(
                cfg,
                AcpServerConfig::default(),
                writer_tx,
                Arc::clone(&store),
            )
            .with_allow_webchat_policy(true),
        );

        // Vanilla IDE/CLI ACP session preserves exclude_memory = true.
        let ide_res = server
            .handle_session_new(&serde_json::json!({ "agentAlias": "test-agent" }))
            .await
            .unwrap();
        let ide_sid = ide_res["sessionId"].as_str().unwrap().to_string();
        {
            let sessions = server.sessions.lock().await;
            let session = sessions.get(&ide_sid).unwrap().session.lock().await;
            assert_eq!(
                session
                    .consolidation_memory
                    .as_ref()
                    .map(|memory| memory.name()),
                None,
                "vanilla ACP session must preserve exclude_memory = true"
            );
        }
        assert_eq!(
            store
                .load_session(&ide_sid)
                .unwrap()
                .unwrap()
                .interaction_surface,
            None
        );

        // WebChat ACP session enables the agent's configured memory backend
        // and persists interaction_surface = "webchat" for session/load restore.
        let web_res = server
            .handle_session_new(&serde_json::json!({
                "agentAlias": "test-agent",
                "interactionSurface": "webchat"
            }))
            .await
            .unwrap();
        let web_sid = web_res["sessionId"].as_str().unwrap().to_string();
        {
            let sessions = server.sessions.lock().await;
            let session = sessions.get(&web_sid).unwrap().session.lock().await;
            assert_ne!(
                session
                    .consolidation_memory
                    .as_ref()
                    .map(|memory| memory.name()),
                None,
                "webchat ACP session must attach configured persistent memory"
            );
        }
        assert_eq!(
            store
                .load_session(&web_sid)
                .unwrap()
                .unwrap()
                .interaction_surface
                .as_deref(),
            Some("webchat")
        );

        // Closing and loading the webchat session restores persistent memory.
        server
            .handle_session_close(&serde_json::json!({ "sessionId": web_sid }))
            .await
            .unwrap();
        server
            .handle_session_load(&serde_json::json!({ "sessionId": web_sid }))
            .await
            .unwrap();
        {
            let sessions = server.sessions.lock().await;
            let session = sessions.get(&web_sid).unwrap().session.lock().await;
            assert_ne!(
                session
                    .consolidation_memory
                    .as_ref()
                    .map(|memory| memory.name()),
                None,
                "reloaded webchat session must restore persistent memory policy"
            );
        }
    }

    #[tokio::test]
    async fn webchat_session_new_returns_needs_onboarding_when_unconfigured() {
        let server = AcpServer::new(Config::default(), AcpServerConfig::default())
            .with_allow_webchat_policy(true);
        let err = server
            .handle_session_new(&serde_json::json!({
                "interactionSurface": "webchat"
            }))
            .await
            .expect_err("unconfigured webchat session/new must return NEEDS_ONBOARDING");
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(
            err.wire_data(),
            Some(serde_json::json!({
                "code": "NEEDS_ONBOARDING",
                "error": "needs_onboarding",
                "url": "/onboard",
            }))
        );
    }

    #[test]
    fn safeguard_fallback_and_budget_warning_notifications_match_contract() {
        let notice = SafeguardFallbackNotice {
            kind: zeroclaw_providers::SafeguardFallbackKind::ClientAndServer,
            requested_model: "claude-sonnet-4-6".to_string(),
            served_model: "claude-haiku-4-5".to_string(),
            category: Some("internal-classifier-secret".to_string()),
        };
        let notif = AcpServer::safeguard_fallback_notification("sid-1", Some(&notice))
            .expect("notification must be emitted");
        assert_eq!(notif.method, "_zeroclaw/safeguard_fallback");
        assert_eq!(notif.params["sessionId"], "sid-1");
        assert_eq!(notif.params["fallbackKind"], "client_server");
        assert_eq!(notif.params["requestedModel"], "claude-sonnet-4-6");
        assert_eq!(notif.params["servedModel"], "claude-haiku-4-5");
        assert!(
            notif.params.get("category").is_none(),
            "classifier category must never cross the wire"
        );
        assert!(AcpServer::safeguard_fallback_notification("sid-1", None).is_none());

        let warning = notification_for_turn_event(
            "sid-1",
            &TurnEvent::BudgetWarning {
                current_usd: 8.5,
                limit_usd: 10.0,
                period: zeroclaw_api::agent::BudgetWarningPeriod::Day,
            },
        )
        .expect("budget warning notification must be emitted");
        assert_eq!(warning.method, "_zeroclaw/budget_warning");
        assert_eq!(warning.params["sessionId"], "sid-1");
        assert_eq!(warning.params["currentUsd"], 8.5);
        assert_eq!(warning.params["limitUsd"], 10.0);
        assert_eq!(warning.params["period"], "day");
    }

    #[tokio::test]
    async fn session_steer_validates_state_enqueues_input_and_reports_full_queue() {
        let cwd = tempfile::tempdir().unwrap();
        let (writer_tx, _rx) = tokio::sync::mpsc::channel::<String>(16);
        let server = Arc::new(AcpServer::new_with_writer(
            make_test_config(cwd.path()),
            AcpServerConfig::default(),
            writer_tx,
        ));

        let sid = server
            .handle_session_new(&serde_json::json!({ "agentAlias": "test-agent" }))
            .await
            .unwrap()["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        // Empty content -> EMPTY_CONTENT.
        let empty_err = server
            .handle_session_steer(&serde_json::json!({ "sessionId": sid, "content": "" }))
            .await
            .expect_err("empty content must fail");
        assert_eq!(empty_err.code, INVALID_PARAMS);
        assert_eq!(
            empty_err.wire_data(),
            Some(serde_json::json!({ "code": "EMPTY_CONTENT" }))
        );

        // No running turn -> STEERING_CLOSED.
        let idle_err = server
            .handle_session_steer(&serde_json::json!({ "sessionId": sid, "content": "pivot" }))
            .await
            .expect_err("idle session must reject steering");
        assert_eq!(idle_err.code, INVALID_PARAMS);
        assert_eq!(
            idle_err.wire_data(),
            Some(serde_json::json!({ "code": "STEERING_CLOSED" }))
        );

        // Register a 1-slot steering channel simulating an in-flight turn.
        let (steer_tx, mut steer_rx) = tokio::sync::mpsc::channel::<SteeringInput>(1);
        server.register_steering_sender(&sid, steer_tx);

        let accepted = server
            .handle_session_steer(&serde_json::json!({
                "sessionId": sid,
                "content": "focus on tests"
            }))
            .await
            .unwrap();
        assert_eq!(accepted["accepted"], true);

        // Second message fills the 1-slot queue -> STEERING_QUEUE_FULL.
        let full_err = server
            .handle_session_steer(&serde_json::json!({
                "sessionId": sid,
                "content": "overflow"
            }))
            .await
            .expect_err("full steering queue must fail");
        assert_eq!(full_err.code, SESSION_BUSY);
        assert_eq!(
            full_err.wire_data(),
            Some(serde_json::json!({ "code": "STEERING_QUEUE_FULL" }))
        );

        let received = steer_rx.recv().await.expect("steering input delivered");
        assert_eq!(received.text(), "focus on tests");
        server.remove_steering_sender(&sid);
    }

    #[test]
    fn webchat_requested_session_id_is_scoped_and_validated() {
        let requested = "123e4567-e89b-12d3-a456-426614174000";
        let params = serde_json::json!({
            "_meta": { "zeroclaw": { "sessionId": requested } }
        });
        assert_eq!(
            AcpServer::requested_webchat_session_id(&params, AcpSessionPolicy::webchat()).unwrap(),
            Some(requested.to_string())
        );
        let error = AcpServer::requested_webchat_session_id(&params, AcpSessionPolicy::default())
            .expect_err("IDE clients must not select session ids");
        assert_eq!(error.code, INVALID_PARAMS);
        let error = AcpServer::requested_webchat_session_id(
            &serde_json::json!({
                "_meta": { "zeroclaw": { "sessionId": "not-a-uuid" } }
            }),
            AcpSessionPolicy::webchat(),
        )
        .expect_err("WebChat session ids must be UUIDs");
        assert_eq!(error.code, INVALID_PARAMS);
    }

    #[tokio::test]
    async fn unscoped_restore_distinguishes_missing_and_forbidden() {
        let dir = tempfile::tempdir().unwrap();
        let store = AcpSessionStore::new(dir.path()).unwrap();
        store
            .create_session("foreign", "alpha", "/tmp", Some("owner"))
            .unwrap();
        store
            .create_session("killed", "alpha", "/tmp", None)
            .unwrap();
        store.create_session("live", "alpha", "/tmp", None).unwrap();
        assert!(store.mark_session_killed("killed").unwrap());
        let server = AcpServer::new_with_store(
            Config::default(),
            AcpServerConfig::default(),
            Arc::new(store),
        );
        for (id, code) in [
            ("missing", SESSION_NOT_FOUND),
            ("foreign", FORBIDDEN),
            ("killed", FORBIDDEN),
        ] {
            let params = serde_json::json!({"sessionId": id});
            assert_eq!(
                server.handle_session_load(&params).await.unwrap_err().code,
                code
            );
            assert_eq!(
                server
                    .handle_session_resume(&params)
                    .await
                    .unwrap_err()
                    .code,
                code
            );
        }
        assert!(server.loading_sessions.lock().await.is_empty());
        for id in ["foreign", "killed"] {
            let params = serde_json::json!({"sessionId": id, "name": "Project"});
            assert_eq!(
                server
                    .handle_session_rename(&params)
                    .await
                    .unwrap_err()
                    .code,
                FORBIDDEN
            );
        }
        let too_long = serde_json::json!({"sessionId": "live", "name": "å".repeat(201)});
        assert_eq!(
            server
                .handle_session_rename(&too_long)
                .await
                .unwrap_err()
                .code,
            INVALID_PARAMS
        );
        let params = serde_json::json!({"sessionId": "live", "name": " Project "});
        assert_eq!(
            server.handle_session_rename(&params).await.unwrap(),
            serde_json::json!({"sessionId": "live", "name": "Project"})
        );
        let list = server.handle_session_list().await.unwrap();
        let sessions = list["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["sessionId"], "live");
        assert_eq!(sessions[0]["name"], "Project");
    }
}
