//! RPC session state.

use crate::agent::agent::{Agent, TurnEvent};
use crate::agent::dispatcher::ToolDispatcher;
use crate::config_application::ConfigApplicationTarget;
use crate::live_config_authority::LiveConfigAuthority;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Mutex;
use zeroclaw_api::plan::PlanEntry;
use zeroclaw_infra::session_queue::SessionActorQueue;
use zeroclaw_providers::ModelProvider;

/// Error returned by [`SessionStore::lock_model_provider_update_with_timeout`].
#[derive(Debug)]
pub(crate) enum WaitForProviderUpdateError {
    /// The session no longer exists.
    SessionNotFound,
    /// The update lock was not released within the requested timeout.
    Timeout,
}

/// One transient, generation-bound provider publication. Every field is
/// derived from the same config snapshot and committed under the session
/// generation fence; this is a transfer object, not another source of truth.
pub(crate) struct ModelProviderUpdate {
    pub model_provider: Box<dyn ModelProvider>,
    pub model_provider_name: String,
    pub model_name: String,
    pub model_route_resolver: Arc<zeroclaw_providers::router::ModelRouteResolver>,
    pub tool_dispatcher: Box<dyn ToolDispatcher>,
    pub config_generation: Arc<zeroclaw_config::schema::Config>,
    pub temperature: Option<Option<f64>>,
    pub multimodal_config: zeroclaw_config::schema::MultimodalConfig,
}

/// How many configs a turn's model is built from, when each changes before the
/// build is done.
const TURN_CHOICE_ATTEMPTS: usize = 3;

/// One prepared binding per session, even when several settings change
/// during a turn.
struct PendingProvider {
    update: ModelProviderUpdate,
    receipts: PendingReceipts,
    /// Only a write racing a turn can lose to its explicit model switch.
    /// An idle Agent reader can delay installation without changing priority.
    during_turn: bool,
}

/// Saved settings that wait for a binding. Each path keeps the revision that
/// actually changed it.
struct PendingReceipts {
    authority: LiveConfigAuthority,
    revisions: std::collections::BTreeMap<Vec<String>, zeroclaw_config::live::ConfigRevision>,
}

impl ModelProviderUpdate {
    fn apply_to(self, agent: &mut Agent) {
        agent.set_model_provider(self.model_provider);
        agent.set_model_provider_name(self.model_provider_name);
        agent.set_model_name(self.model_name);
        agent.set_model_route_resolver(self.model_route_resolver);
        agent.set_tool_dispatcher(self.tool_dispatcher);
        agent.set_multimodal_config(self.multimodal_config);
        agent.set_config_generation(self.config_generation);
        if let Some(temperature) = self.temperature {
            agent.set_temperature(temperature);
        }
    }

    /// The binding a turn's model switch builds, from `config` rather than the
    /// generation that turn was admitted with. A switch keeps the temperature.
    fn for_turn_choice(
        config: Arc<zeroclaw_config::schema::Config>,
        agent_alias: &str,
        model_provider_ref: &str,
        model: &str,
    ) -> anyhow::Result<Self> {
        let agent_cfg = config
            .resolved_agent_config(agent_alias)
            .or_else(|| config.agent(agent_alias).cloned())
            .ok_or_else(|| {
                anyhow::Error::msg(format!("agent `{agent_alias}` is not configured"))
            })?;
        let (model_provider, model_route_resolver) = crate::agent::agent::config_switch_provider(
            &config,
            agent_alias,
            model_provider_ref,
            model,
        )?;
        let tool_dispatcher = crate::agent::agent::tool_dispatcher_for_provider(
            &agent_cfg,
            model_provider.as_ref(),
            model,
        );
        Ok(Self {
            model_provider,
            model_provider_name: model_provider_ref.to_owned(),
            model_name: model.to_owned(),
            model_route_resolver,
            tool_dispatcher,
            multimodal_config: config.multimodal.clone(),
            config_generation: config,
            temperature: None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelCause {
    /// `session/cancel` RPC arrived over the client channel. The actor is not
    /// verified here: a human interrupt and a programmatic client cancel (new
    /// prompt superseding an in-flight turn, reconnect, client-side timeout,
    /// pane teardown) all land on this path. Attribute to the channel, not a user.
    ClientRpc,
    /// Explicit `session/kill` from the dashboard or admin RPC.
    AdminKill,
    /// `session/abort` from an operator connection that need not own the
    /// session's client.
    OperatorAbort,
    /// The session was explicitly removed/torn down while a turn was live.
    SessionRemoved,
    /// A channel configuration generation was retired while a turn was live.
    ChannelGeneration,
    /// The RPC connection generation that accepted the turn was closed.
    /// This includes EOF and daemon reload cancellation. The turn must not
    /// outlive the outbound channel that owns its notifications.
    ConnectionClosed,
}

impl CancelCause {
    pub fn as_str(self) -> &'static str {
        match self {
            CancelCause::ClientRpc => "client_rpc",
            CancelCause::AdminKill => "admin_kill",
            CancelCause::OperatorAbort => "operator_abort",
            CancelCause::SessionRemoved => "session_removed",
            CancelCause::ChannelGeneration => "channel_generation",
            CancelCause::ConnectionClosed => "connection_closed",
        }
    }
}

/// Result of [`SessionStore::steer_session_for_generation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerOutcome {
    Accepted,
    /// The running turn's steering queue is full.
    QueueFull,
    /// No turn is running, or it stopped accepting steering.
    NoActiveTurn,
}

pub use zeroclaw_rpc_proto::types::SessionOverrides;

/// An entry in the per-session upload index (content-addressed by SHA-256).
#[derive(Clone, Debug)]
pub struct UploadEntry {
    pub ref_id: String,
    pub marker: String,
    pub workspace_path: String,
    pub size_bytes: u64,
}

/// Canonical transport owner plus revocation for steering already queued by it.
/// Dropping the binding revokes it on every removal and replacement path.
#[derive(Default)]
struct SessionOwnerBinding {
    tui_id: Option<String>,
    revoked: tokio_util::sync::CancellationToken,
}

impl SessionOwnerBinding {
    fn rebind(&mut self, tui_id: Option<String>) {
        if self.tui_id != tui_id {
            self.revoked.cancel();
            self.revoked = tokio_util::sync::CancellationToken::new();
            self.tui_id = tui_id;
        }
    }
}

impl Drop for SessionOwnerBinding {
    fn drop(&mut self) {
        self.revoked.cancel();
    }
}

pub struct RpcSession {
    pub agent: Arc<Mutex<Agent>>,
    lifecycle_lease: Option<crate::live_config_authority::AgentSessionLease>,
    /// The same immutable map the Agent's shell tool executes with. Sharing
    /// it lets admission inspect the incarnation without locking an active turn.
    forwarded_environment: Option<crate::tools::ForwardedEnvironment>,
    /// Share the Agent's canonical channel map so steering can recheck live
    /// capabilities without acquiring the Agent mutex held by its turn.
    reaction_channels: crate::tools::PerToolChannelHandle,
    /// Orders provider refreshes and configuration within this session.
    model_provider_update: Arc<Mutex<()>>,
    /// Serializes direct edits with admission only. A turn releases this
    /// after pinning its provider generation, before the stream can block.
    provider_admission: Arc<Mutex<()>>,
    /// A prompt past provider admission owns the strong handle. An aborted
    /// handler releases it even when it cannot run turn cleanup. An edit
    /// prepared during that turn keeps a copy until it is published.
    admitted_provider_turn: std::sync::Weak<()>,
    /// Owned by this incarnation. Newer direct edits replace this one slot.
    next_provider: Option<Box<PendingProvider>>,
    pub created_at: Instant,
    pub last_active: Instant,
    pub agent_alias: String,
    pub workspace_dir: String,
    pub overrides: SessionOverrides,
    pub uploads: HashMap<String, UploadEntry>,
    pub plan: Vec<PlanEntry>,
    /// Active best-effort ACP plan-persistence failure for this live session.
    /// Cleared on durable recovery and dropped automatically when the session
    /// retires.
    pub plan_persistence_failure: Option<zeroclaw_rpc_proto::types::PlanPersistenceOperation>,
    pub chat_mode: crate::rpc::types::ChatMode,
    pub interaction_surface: Option<crate::agent::prompt::InteractionSurface>,
    owner_binding: SessionOwnerBinding,
    /// Monotonic generation counter stamped by `SessionStore::insert`.
    /// Provider-refresh callers capture this before building a provider box
    /// and pass it to `SessionStore::apply_model_provider` so stale work
    /// cannot mutate a successor installed under the same session ID.
    pub generation: u64,
    /// Set when this session was published with a provider/resolver binding
    /// whose config generation is not yet confirmed — today, an ACP
    /// rehydration that lost the race for `config_write_lock` and was
    /// therefore excluded from an in-flight refresh transaction's
    /// `list_ids()` snapshot.
    ///
    /// Between insertion and reconciliation the session is live but its
    /// binding is provisional: dispatch would use the construction-time
    /// provider while canonical config has already moved on. Consumers that
    /// must observe one coherent generation (`session/prompt`,
    /// `session/configure`) await this before proceeding; reconciliation or a
    /// later ordinary refresh clears it and wakes them only after publishing
    /// the committed binding.
    ///
    /// `None` is the steady state — a session inserted with a confirmed
    /// binding never carries one, so the common path costs one `Option`
    /// check.
    pending_generation: Option<Arc<tokio::sync::Notify>>,

    /// Owning principal for session isolation. `None` for sessions created
    /// by unscoped connections (shared operator, admin): such sessions are
    /// visible to unscoped connections and invisible to scoped principals.
    pub owner_principal_id: Option<String>,
}

/// Where a session's durable row lives. Exactly one durable location is
/// authoritative for a resolved session; readers and destroyers act on it and
/// never search again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DurableSession {
    /// A chat-backend row under this exact storage key (`rpc_<id>`,
    /// `gw_<id>`, or the raw id for channel sessions).
    Chat { key: String },
    /// A row in the dedicated ACP session store, keyed by the session UUID.
    Acp,
}

/// The canonical resolution of a session id: the live incarnation (if any),
/// the durable row (if any), and the ONE owner every located record agrees
/// on. Built by the dispatcher's resolver, which refuses ids whose records
/// disagree about their owner, so authorization and every subsequent read or
/// destruction concern the same stored resource.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRecord {
    /// Generation of the live incarnation, when one is present. Operations
    /// re-validate this exact value at their admission boundary.
    pub live_generation: Option<u64>,
    /// The durable row, when one exists.
    pub durable: Option<DurableSession>,
    /// The owning principal; `None` for legacy / unscoped-creator records.
    pub owner: Option<String>,
}

/// Canonical live-session data returned when `session/new` reattaches to an
/// ID that is already present in the process-local session store.
pub struct ResumedRpcSession {
    pub generation: u64,
    pub agent: Arc<Mutex<Agent>>,
    pub agent_alias: String,
    pub workspace_dir: String,
    pub message_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResumeExistingError {
    DifferentAgent,
    DifferentChatMode,
    DifferentInteractionSurface,
    DifferentPrincipal,
    StaleIncarnation,
}

impl ResumeExistingError {
    pub(crate) const fn message(self) -> &'static str {
        match self {
            Self::DifferentAgent => "session belongs to a different agent",
            Self::DifferentChatMode => "session uses a different chat mode",
            Self::DifferentInteractionSurface => {
                "ACP session belongs to a different interaction surface"
            }
            Self::DifferentPrincipal => "session not found or not owned by this principal",
            Self::StaleIncarnation => "session changed while resuming",
        }
    }
}

impl RpcSession {
    pub(crate) fn retained_environment(&self) -> Option<&crate::tools::ForwardedEnvironment> {
        self.forwarded_environment.as_ref()
    }

    pub fn new(
        agent: Agent,
        alias: &str,
        workspace: &str,
        chat_mode: crate::rpc::types::ChatMode,
    ) -> Self {
        Self {
            forwarded_environment: agent.forwarded_environment(),
            reaction_channels: Arc::clone(&agent.channel_handles().reaction),
            agent: Arc::new(Mutex::new(agent)),
            lifecycle_lease: None,
            model_provider_update: Arc::new(Mutex::new(())),
            provider_admission: Arc::new(Mutex::new(())),
            admitted_provider_turn: std::sync::Weak::new(),
            next_provider: None,
            created_at: Instant::now(),
            last_active: Instant::now(),
            agent_alias: alias.to_string(),
            workspace_dir: workspace.to_string(),
            overrides: SessionOverrides::default(),
            uploads: HashMap::new(),
            plan: Vec::new(),
            plan_persistence_failure: None,
            chat_mode,
            interaction_surface: None,
            owner_binding: SessionOwnerBinding::default(),
            generation: 0,
            pending_generation: None,
            owner_principal_id: None,
        }
    }

    /// `turn_choice` comes from [`SessionStore::rebuild_turn_choice`].
    pub(super) fn admit_provider_turn(
        &mut self,
        id: &str,
        agent: &mut Agent,
        turn_choice: Option<ModelProviderUpdate>,
    ) -> Arc<()> {
        self.install_next_provider(id, agent, turn_choice);
        let lifetime = Arc::new(());
        self.admitted_provider_turn = Arc::downgrade(&lifetime);
        lifetime
    }

    /// Whether the last turn chose a model while an edit waited for it to end.
    /// The turn built that model from the older config it was admitted with.
    fn turn_choice_waits(&self, agent: &Agent) -> bool {
        agent.turn_model_switched()
            && self
                .next_provider
                .as_ref()
                .is_some_and(|next| next.during_turn)
    }

    /// Install the waiting binding with both the canonical session and its
    /// Agent held. The turn's own choice of profile and model outlives the
    /// edits that raced it, and `turn_choice` is that choice with them.
    fn install_next_provider(
        &mut self,
        id: &str,
        agent: &mut Agent,
        turn_choice: Option<ModelProviderUpdate>,
    ) {
        if turn_choice.is_none() && self.turn_choice_waits(agent) {
            // Keep both until the end of the turn or the next prompt, where
            // the choice can be rebuilt.
            return;
        }
        let Some(next) = self.next_provider.take() else {
            return;
        };
        let mut selection = self.overrides.clone();
        let update = match turn_choice {
            Some(mut choice) => {
                // Promotion can make a fallback's temperature effective without
                // a receipt for that field. Keep the prepared value (including
                // a clear) only when the turn chose that same profile.
                if choice.model_provider_name == next.update.model_provider_name {
                    choice.temperature = next.update.temperature;
                }
                selection.model_provider = Some(choice.model_provider_name.clone());
                selection.model = Some(choice.model_name.clone());
                choice
            }
            None => next.update,
        };
        self.bind_provider(id, agent, update, &selection, Some(next.receipts));
        if let Some(notify) = self.pending_generation.take() {
            notify.notify_waiters();
        }
    }

    /// Install a newer binding in place of any that waits.
    fn replace_next_provider(&mut self, id: &str, agent: &mut Agent, update: ModelProviderUpdate) {
        let receipts = self.next_provider.take().map(|next| next.receipts);
        self.bind_provider(id, agent, update, &self.overrides, receipts);
    }

    /// Install one binding, then settle the edits that waited for it. The
    /// selection can have changed since each was queued, so only the ones this
    /// binding reads count as applied.
    fn bind_provider(
        &self,
        id: &str,
        agent: &mut Agent,
        mut update: ModelProviderUpdate,
        selection: &SessionOverrides,
        receipts: Option<PendingReceipts>,
    ) {
        let config = Arc::clone(&update.config_generation);
        let primary = update.model_provider_name.clone();
        let used = |path: &[String]| {
            super::dispatch::binding_uses_path(&config, selection, &primary, path)
        };
        if update.temperature.is_none()
            && receipts.as_ref().is_some_and(|receipts| {
                receipts.revisions.keys().any(|path| {
                    path.last().is_some_and(|field| field == "temperature") && used(path)
                })
            })
        {
            // Choosing a model leaves the temperature alone. An edit to that
            // profile's own temperature still has to arrive with it.
            let profile = config.providers.models.find_by_name(&primary);
            update.temperature = Some(profile.and_then(|(_, _, profile)| profile.temperature));
        }
        // A profile setting cannot take precedence over a session setting.
        if let Some(temperature) = self.overrides.temperature {
            update.temperature = Some(Some(temperature));
        }
        update.apply_to(agent);
        let Some(PendingReceipts {
            authority,
            revisions,
        }) = receipts
        else {
            return;
        };
        let target = ConfigApplicationTarget::Session {
            id: id.to_owned(),
            generation: self.generation,
        };
        for (path, revision) in revisions {
            if used(&path) {
                authority.complete_application(revision, &target, &[path], true);
            } else {
                authority.withdraw_pending_application(revision, &target, &[path]);
            }
        }
    }

    /// Mark this session as published with a provisional binding. The
    /// returned notifier is handed to the reconciliation and refresh paths,
    /// which call `SessionStore::clear_pending_generation` only after a
    /// committed binding has been published for this session generation.
    pub fn with_pending_generation(mut self, notify: Arc<tokio::sync::Notify>) -> Self {
        self.pending_generation = Some(notify);
        self
    }

    /// Bind this session to a TUI owner.
    pub fn with_owner(mut self, tui_id: Option<String>) -> Self {
        self.owner_binding.rebind(tui_id);
        self
    }

    pub fn owner_tui_id(&self) -> Option<&str> {
        self.owner_binding.tui_id.as_deref()
    }

    pub fn with_interaction_surface(
        mut self,
        interaction_surface: Option<crate::agent::prompt::InteractionSurface>,
    ) -> Self {
        self.interaction_surface = interaction_surface;
        self
    }

    /// Bind this session to its owning principal (scoped principals only;
    /// unscoped connections pass `None`).
    pub fn with_owner_principal(mut self, principal_id: Option<String>) -> Self {
        self.owner_principal_id = principal_id;
        self
    }

    pub fn with_lifecycle_lease(
        mut self,
        lifecycle_lease: crate::live_config_authority::AgentSessionLease,
    ) -> Self {
        self.lifecycle_lease = Some(lifecycle_lease);
        self
    }
}

#[cfg(test)]
type GatedOpPause = (
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
);

#[cfg(test)]
type PromptRegistrationPause = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

/// A cancellation token is owned by one admitted prompt and, when it comes
/// from a real prompt path, one concrete session incarnation.
type CancelTokenEntry = (u64, Option<u64>, tokio_util::sync::CancellationToken);
#[cfg(test)]
type RetirementCommitHook = Box<dyn FnMut(bool) + Send>;

#[cfg(test)]
type PromptRehydrationPause = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

#[cfg(test)]
type RemovalSignalPause = (
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
);

#[cfg(test)]
type RehydrateSeedPause = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

struct AdminKillFence {
    session_generation: u64,
    outstanding_guards: usize,
}

/// A live session owned by a TUI identity: what deciding whether to retire it
/// as orphaned needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedSession {
    pub id: String,
    pub generation: u64,
    pub owner_tui_id: String,
    pub last_active: Instant,
}

pub struct SessionStore {
    sessions: Mutex<HashMap<String, RpcSession>>,
    #[cfg(test)]
    model_provider_update_waiting: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    agent_lock_waiting: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    pending_generation_waiting: Arc<tokio::sync::Notify>,
    // (registration generation, owning session generation, token). The
    // session generation is absent only for legacy/test registrations;
    // lifecycle requests must not use an unbound token to affect a concrete
    // session incarnation.
    cancel_tokens: std::sync::Mutex<HashMap<String, CancelTokenEntry>>,
    cancel_generation: std::sync::atomic::AtomicU64,
    cancel_causes: std::sync::Mutex<HashMap<String, CancelCause>>,
    /// An administrative kill is terminal for the observed session
    /// incarnation. Unlike a pre-registration cancellation latch, this fence
    /// also covers prompts still waiting for the actor permit, so they cannot
    /// start provider work between interrupting the active turn and durable
    /// kill finalization. This map owns the count of outstanding Kill guards
    /// for the current incarnation; each guard releases only its own share.
    admin_kill_fences: std::sync::Mutex<HashMap<String, AdminKillFence>>,
    /// Steering sender of each session's running turn, keyed by the same
    /// generation as its cancel token so the turn's exit removes exactly its
    /// own entry.
    steering: std::sync::Mutex<
        HashMap<String, (u64, tokio::sync::mpsc::Sender<crate::agent::SteeringInput>)>,
    >,
    cancel_tokens_changed: Arc<tokio::sync::Notify>,
    max_sessions: usize,
    pub session_queue: Arc<SessionActorQueue>,
    /// Monotonic counter incremented on every `insert` that installs or
    /// replaces a session entry. Captured by provider-refresh callers so
    /// `apply_model_provider` can reject work from a stale instance.
    session_generation: std::sync::atomic::AtomicU64,
    /// Test-only gate: when set, `configure_authorized` and
    /// `apply_model_provider` signal `entered` on entry, wait on
    /// `release`, then signal `done` on exit, letting a regression test
    /// atomically replace the session and wait for completion.
    #[cfg(test)]
    test_effect_pauses: std::sync::Mutex<HashMap<&'static str, RehydrateSeedPause>>,
    #[cfg(test)]
    test_gated_op_pause: std::sync::Mutex<Option<GatedOpPause>>,
    #[cfg(test)]
    test_prompt_registration_pause: std::sync::Mutex<Option<PromptRegistrationPause>>,
    #[cfg(test)]
    test_prompt_execution_pause: std::sync::Mutex<Option<PromptRegistrationPause>>,
    /// Test-only pause right after `session/steer` or `session/abort` has
    /// taken its identity snapshot and before it acts. Fires once.
    #[cfg(test)]
    test_control_pause: std::sync::Mutex<Option<PromptRegistrationPause>>,
    #[cfg(test)]
    pub(crate) rehydration_publication_waiting: tokio::sync::Notify,
    #[cfg(test)]
    pub(crate) test_rehydration_published_pause: std::sync::Mutex<Option<PromptRegistrationPause>>,
    /// Test-only pause in `session/configure` right before it checks whether
    /// the session is live, so another request can restore it first.
    #[cfg(test)]
    pub(crate) test_configure_live_lookup_pause: std::sync::Mutex<Option<PromptRegistrationPause>>,
    #[cfg(test)]
    pub(crate) test_construction_publication_pause:
        std::sync::Mutex<Option<PromptRegistrationPause>>,
    #[cfg(test)]
    test_prompt_rehydration_pause: std::sync::Mutex<Option<PromptRehydrationPause>>,
    /// Test-only pause after a removal handler captures the target generation
    /// but before it signals an in-flight turn.
    #[cfg(test)]
    test_removal_signal_pause: std::sync::Mutex<Option<RemovalSignalPause>>,
    #[cfg(test)]
    test_prompt_admission_hook: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Test-only pause before a rehydrated candidate is seeded and published.
    #[cfg(test)]
    test_rehydrate_seed_pause: std::sync::Mutex<Option<RehydrateSeedPause>>,
    /// Test-only pause at the one wait an incarnation-bound upload commit
    /// makes: just before it takes the session map. Taken by the first commit
    /// that reaches it.
    #[cfg(test)]
    test_upload_commit_pause: std::sync::Mutex<Option<RehydrateSeedPause>>,
    /// Test-only hook an upload commit runs between its final authority
    /// check and its write, while it holds the authority lease. Taken by the
    /// first commit that reaches it.
    #[cfg(test)]
    test_upload_effect_hook: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Test-only hook an upload commit runs right after its write and index
    /// insert, while it still holds the authority lease. Taken by the first
    /// commit that reaches it.
    #[cfg(test)]
    test_upload_written_hook: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Test-only pause in orphan retirement, after a session is judged due
    /// and before it is removed. Taken by the first retirement that reaches it.
    #[cfg(test)]
    test_retirement_pause: std::sync::Mutex<Option<PromptRegistrationPause>>,
    /// Test-only pause inside the removal step of orphan retirement, while it
    /// holds the session map. Taken by the first removal that reaches it.
    #[cfg(test)]
    test_retirement_removal_pause: std::sync::Mutex<Option<PromptRegistrationPause>>,
    /// Test-only observer immediately before and after the synchronous
    /// retirement removal, after its final eligibility check.
    #[cfg(test)]
    test_retirement_commit_hook: std::sync::Mutex<Option<RetirementCommitHook>>,
}

/// Generation-owned handle for the canonical cancellation-token registration.
///
/// The token map in [`SessionStore`] remains the source of truth. This handle
/// only guarantees that the exact generation installed by one admitted prompt
/// is removed on every exit path, including setup failures before provider
/// execution starts.
pub(crate) struct CancelTokenRegistration<'a> {
    store: &'a SessionStore,
    session_id: &'a str,
    generation: Option<u64>,
}

/// Releases one share of the generation-bound administrative Kill fence on
/// every handler exit. The last guard clears it, including when durable
/// termination fails and the session survives.
pub(crate) struct LifecycleCancellation<'a> {
    store: &'a SessionStore,
    session_id: String,
    session_generation: u64,
    admin_kill_fence: bool,
}

impl Drop for LifecycleCancellation<'_> {
    fn drop(&mut self) {
        if self.admin_kill_fence {
            let mut fences = self
                .store
                .admin_kill_fences
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(fence) = fences.get_mut(&self.session_id)
                && fence.session_generation == self.session_generation
            {
                if fence.outstanding_guards > 1 {
                    fence.outstanding_guards -= 1;
                } else {
                    fences.remove(&self.session_id);
                }
            }
        }
    }
}

impl CancelTokenRegistration<'_> {
    /// Drain the turn's cancellation attribution before unregistering the
    /// token. `remove_cancel_token` intentionally clears any leftover cause.
    pub(crate) fn finish(mut self) -> Option<CancelCause> {
        let cause = self.store.take_cancel_cause(self.session_id);
        if let Some(generation) = self.generation.take() {
            self.store.remove_cancel_token(self.session_id, generation);
        }
        cause
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
            .expect("an active prompt registration must retain its generation")
    }
}

impl Drop for CancelTokenRegistration<'_> {
    fn drop(&mut self) {
        if let Some(generation) = self.generation.take() {
            self.store.remove_cancel_token(self.session_id, generation);
        }
    }
}

impl SessionStore {
    pub fn new(max_sessions: usize, session_queue: Arc<SessionActorQueue>) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            #[cfg(test)]
            model_provider_update_waiting: Arc::new(tokio::sync::Notify::new()),
            #[cfg(test)]
            agent_lock_waiting: Arc::new(tokio::sync::Notify::new()),
            #[cfg(test)]
            pending_generation_waiting: Arc::new(tokio::sync::Notify::new()),
            cancel_tokens: std::sync::Mutex::new(HashMap::new()),
            cancel_generation: std::sync::atomic::AtomicU64::new(0),
            cancel_causes: std::sync::Mutex::new(HashMap::new()),
            admin_kill_fences: std::sync::Mutex::new(HashMap::new()),
            steering: std::sync::Mutex::new(HashMap::new()),
            cancel_tokens_changed: Arc::new(tokio::sync::Notify::new()),
            max_sessions,
            session_queue,
            session_generation: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            test_effect_pauses: std::sync::Mutex::new(HashMap::new()),
            #[cfg(test)]
            test_gated_op_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_prompt_registration_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_prompt_execution_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_control_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            rehydration_publication_waiting: tokio::sync::Notify::new(),
            #[cfg(test)]
            test_rehydration_published_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_configure_live_lookup_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_construction_publication_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_prompt_rehydration_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_removal_signal_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_prompt_admission_hook: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_rehydrate_seed_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_upload_commit_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_upload_effect_hook: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_upload_written_hook: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_retirement_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_retirement_removal_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_retirement_commit_hook: std::sync::Mutex::new(None),
        }
    }

    pub async fn insert(&self, id: String, session: RpcSession) -> Result<u64, &'static str> {
        // Replacement is part of the session actor lifecycle. Serialize it
        // with prompts so a same-ID successor cannot be published midway
        // through a turn admitted for the predecessor.
        let _session_guard = self
            .session_queue
            .acquire(&id)
            .await
            .map_err(|_| "session busy")?;
        self.publish_session(&id, session).await
    }

    /// Publish a session while the caller already owns the session's
    /// admission permit. `handle_session_new` and rehydration drive the whole incarnation —
    /// predecessor wait, transcript load, build, publish, history restore —
    /// under ONE permit acquisition: the transcript is only read after the
    /// predecessor turn has fully finalized, and no prompt can be admitted
    /// against the successor until the caller drops its guard after the
    /// history restore. Re-acquiring the permit internally (as
    /// [`SessionStore::insert`](Self::insert) does) would deadlock against
    /// the caller's guard.
    ///
    /// This absence-safe variant combines the admission permit contract with
    /// [`SessionStore::insert_if_absent`](Self::insert_if_absent)'s refusal
    /// to overwrite a live incarnation: under the caller's permit the slot
    /// was cleared (or never occupied) before the rebuild began, so a live
    /// entry here means a concurrent resume won the race. Two concurrent
    /// resume requests therefore cannot silently replace one another.
    ///
    /// The caller must hold `admission` for exactly `id` (debug-asserted)
    /// and must keep it alive until the published session is fully restored.
    pub async fn insert_admitted_if_absent(
        &self,
        admission: &zeroclaw_infra::session_queue::SessionGuard,
        id: String,
        session: RpcSession,
    ) -> Result<u64, &'static str> {
        debug_assert_eq!(
            admission.session_id(),
            id,
            "insert_admitted_if_absent requires the admission permit for the session being published"
        );
        if self.sessions.lock().await.contains_key(&id) {
            return Err("session already exists");
        }
        self.publish_session(&id, session).await
    }

    /// Map-write half shared by [`SessionStore::insert`](Self::insert) and
    /// [`insert_admitted_if_absent`](Self::insert_admitted_if_absent): stamp the
    /// incarnation generation and publish. Callers own the admission
    /// boundary.
    async fn publish_session(
        &self,
        id: &str,
        mut session: RpcSession,
    ) -> Result<u64, &'static str> {
        let mut sessions = self.sessions.lock().await;
        if sessions.len() >= self.max_sessions {
            return Err("session limit reached");
        }
        let generation = self
            .session_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .wrapping_add(1);
        session.generation = generation;
        sessions.insert(id.to_string(), session);
        Ok(generation)
    }

    /// Publish a newly constructed session only when no live incarnation is
    /// already present. `session/new` uses this at the external boundary so
    /// two concurrent resume requests cannot replace one another, and so a
    /// `session/new` can never replace (and thereby hijack) an existing
    /// session's agent, whoever owns it.
    pub async fn insert_if_absent(
        &self,
        id: String,
        session: RpcSession,
    ) -> Result<(), &'static str> {
        self.publish_prepared(id, session, None).await
    }

    /// Publish a fully prepared incarnation without exposing an empty slot.
    /// The caller holds session admission; the generation check also protects
    /// against removal or replacement by another store-level owner.
    pub(crate) async fn publish_prepared(
        &self,
        id: String,
        session: RpcSession,
        expected_generation: Option<u64>,
    ) -> Result<(), &'static str> {
        self.publish_prepared_with_access(id, session, expected_generation, None)
            .await
    }

    pub(crate) async fn publish_prepared_with_access(
        &self,
        id: String,
        session: RpcSession,
        expected_generation: Option<u64>,
        expected_access: Option<(u64, Option<&str>)>,
    ) -> Result<(), &'static str> {
        self.publish_prepared_authorized(
            id,
            session,
            expected_generation,
            expected_access,
            |_| Ok(()),
            |message| message,
        )
        .await
    }

    pub(crate) async fn publish_prepared_authorized<G, E>(
        &self,
        id: String,
        mut session: RpcSession,
        expected_generation: Option<u64>,
        expected_access: Option<(u64, Option<&str>)>,
        authorize: impl FnOnce(&RpcSession) -> Result<G, E>,
        failure: impl Fn(&'static str) -> E,
    ) -> Result<(), E> {
        let mut sessions = self.sessions.lock().await;
        if let Some((generation, owner)) = expected_access
            && !sessions.get(&id).is_some_and(|current| {
                current.generation == generation && current.owner_tui_id() == owner
            })
        {
            return Err(failure("session changed during preparation"));
        }
        if sessions.get(&id).map(|s| s.generation) != expected_generation {
            return Err(failure(if expected_generation.is_some() {
                "session changed during preparation"
            } else {
                "session already exists"
            }));
        }
        if expected_generation.is_none() && sessions.len() >= self.max_sessions {
            return Err(failure("session limit reached"));
        }
        let _authority = authorize(&session)?;
        let generation = self
            .session_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .wrapping_add(1);
        session.generation = generation;
        sessions.insert(id, session);
        Ok(())
    }

    /// Publish a rehydrated session and bind the admitted prompt's cancel
    /// token to the new incarnation before the session becomes observable.
    pub async fn insert_for_prompt_authorized<G, E>(
        &self,
        id: String,
        mut session: RpcSession,
        cancel_generation: u64,
        authorize: impl FnOnce(&RpcSession) -> Result<G, E>,
        failure: impl Fn(&'static str) -> E,
    ) -> Result<(), E> {
        let mut sessions = self.sessions.lock().await;
        if sessions.len() >= self.max_sessions {
            return Err(failure("session limit reached"));
        }
        if sessions.contains_key(&id) {
            return Err(failure("session already exists"));
        }
        let mut tokens = self.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner());
        let Some((registered_generation, registered_session_generation, _)) = tokens.get_mut(&id)
        else {
            return Err(failure("prompt cancellation registration missing"));
        };
        if *registered_generation != cancel_generation {
            return Err(failure("prompt cancellation registration changed"));
        }
        let _authority = authorize(&session)?;
        let session_generation = self
            .session_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .wrapping_add(1);

        *registered_session_generation = Some(session_generation);
        session.generation = session_generation;
        sessions.insert(id, session);
        Ok(())
    }

    /// Rebind a caller to the canonical live session without replacing its
    /// `Agent`. A supplied session ID is a resume selector: when the live
    /// incarnation already exists, rebuilding it would fork provider history
    /// from an in-flight predecessor turn.
    #[cfg(test)]
    pub(crate) async fn resume_existing(
        &self,
        id: &str,
        agent_alias: &str,
        chat_mode: &crate::rpc::types::ChatMode,
        owner_tui_id: Option<String>,
        expected_access: Option<(u64, Option<&str>)>,
    ) -> Result<Option<ResumedRpcSession>, ResumeExistingError> {
        let result = self
            .resume_existing_authorized(
                id,
                agent_alias,
                chat_mode,
                None,
                owner_tui_id,
                None,
                expected_access,
                |_, _, _, _| Ok::<(), std::convert::Infallible>(()),
            )
            .await?;
        Ok(result.map(|result| match result {
            Ok(session) => session,
            Err(never) => match never {},
        }))
    }

    /// Reattach the live session `id` for a caller, claiming it for
    /// `owner_tui_id`.
    ///
    /// `expected_principal` is the caller's authorization scope: `Some(id)` for a
    /// scoped principal, who may rebind only to a live incarnation stamped
    /// with that exact owner; `None` for an unscoped connection. The check
    /// runs under the store lock against the record being rebound, so a
    /// foreign incarnation installed after an earlier ownership read cannot
    /// be adopted. A scoped mismatch is reported as absent, never as a
    /// distinguishable denial.
    ///
    /// `authorize` then judges the record's agent alias, workspace, forwarded
    /// environment and owning principal before anything changes, under the
    /// same lock that guards the claim, so a caller it refuses neither takes
    /// ownership nor observes a session that was swapped in after the check.
    /// Its refusal comes back as `Ok(Some(Err))`. Ownership and binding are
    /// both required: one says the session is the caller's, the other that
    /// the caller may still run it. Receiving the owner lets a caller that
    /// resolves its authority inside `authorize` judge ownership by that same
    /// resolution, not only by an `expected_owner` computed before the lock.
    pub(crate) async fn resume_existing_authorized<E, G>(
        &self,
        id: &str,
        agent_alias: &str,
        chat_mode: &crate::rpc::types::ChatMode,
        interaction_surface: Option<crate::agent::prompt::InteractionSurface>,
        owner_tui_id: Option<String>,
        expected_principal: Option<&str>,
        expected_access: Option<(u64, Option<&str>)>,
        authorize: impl FnOnce(
            &str,
            &str,
            Option<&crate::tools::ForwardedEnvironment>,
            Option<&str>,
        ) -> Result<G, E>,
    ) -> Result<Option<Result<ResumedRpcSession, E>>, ResumeExistingError> {
        let mut sessions = self.sessions.lock().await;
        let Some(session) = sessions.get_mut(id) else {
            return if expected_access.is_some() {
                Err(ResumeExistingError::StaleIncarnation)
            } else {
                Ok(None)
            };
        };
        if let Some(expected) = expected_principal
            && session.owner_principal_id.as_deref() != Some(expected)
        {
            return Err(ResumeExistingError::DifferentPrincipal);
        }
        if let Some((expected_generation, expected_owner)) = expected_access
            && (session.generation != expected_generation
                || session.owner_tui_id() != expected_owner)
        {
            return Err(ResumeExistingError::StaleIncarnation);
        }
        if session.agent_alias != agent_alias {
            return Err(ResumeExistingError::DifferentAgent);
        }
        if &session.chat_mode != chat_mode {
            return Err(ResumeExistingError::DifferentChatMode);
        }
        if interaction_surface.is_some() && session.interaction_surface != interaction_surface {
            return Err(ResumeExistingError::DifferentInteractionSurface);
        }
        let _authority = match authorize(
            &session.agent_alias,
            &session.workspace_dir,
            session.forwarded_environment.as_ref(),
            session.owner_principal_id.as_deref(),
        ) {
            Ok(guard) => guard,
            Err(refused) => return Ok(Some(Err(refused))),
        };

        if owner_tui_id.is_some() {
            session.owner_binding.rebind(owner_tui_id);
        }
        session.last_active = Instant::now();
        let message_count = session
            .agent
            .try_lock()
            .map(|agent| agent.history().len())
            .unwrap_or_default();
        Ok(Some(Ok(ResumedRpcSession {
            generation: session.generation,
            agent: Arc::clone(&session.agent),
            agent_alias: session.agent_alias.clone(),
            workspace_dir: session.workspace_dir.clone(),
            message_count,
        })))
    }

    pub async fn get_agent(&self, id: &str) -> Option<Arc<Mutex<Agent>>> {
        self.sessions.lock().await.get(id).map(|s| s.agent.clone())
    }

    pub(crate) async fn has_forwarded_environment(&self, id: &str) -> Option<bool> {
        self.sessions.lock().await.get(id).map(|session| {
            session
                .forwarded_environment
                .as_ref()
                .is_some_and(|env| !env.is_empty())
        })
    }

    /// Read execution facts and its live channel map from the authorized incarnation,
    /// without acquiring the Agent mutex held by its running turn. With
    /// `expected_access`, the incarnation must also still be owned by that
    /// transport; the returned token is cancelled once that ownership ends.
    pub(crate) async fn steering_binding_for_generation(
        &self,
        id: &str,
        generation: u64,
        owner: Option<&str>,
        expected_access: Option<(u64, Option<&str>)>,
    ) -> Option<(
        String,
        String,
        bool,
        crate::tools::PerToolChannelHandle,
        tokio_util::sync::CancellationToken,
    )> {
        let sessions = self.sessions.lock().await;
        let session = sessions.get(id).filter(|s| {
            s.generation == generation
                && s.owner_principal_id.as_deref() == owner
                && expected_access.is_none_or(|(expected, tui)| {
                    s.generation == expected && s.owner_tui_id() == tui
                })
        })?;
        Some((
            session.agent_alias.clone(),
            session.workspace_dir.clone(),
            session
                .forwarded_environment
                .as_ref()
                .is_some_and(|env| !env.is_empty()),
            Arc::clone(&session.reaction_channels),
            session.owner_binding.revoked.clone(),
        ))
    }

    pub(crate) async fn lock_model_provider_update(
        &self,
        id: &str,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let lock = self
            .sessions
            .lock()
            .await
            .get(id)
            .map(|session| Arc::clone(&session.model_provider_update))?;
        #[cfg(test)]
        {
            let waiting = Arc::clone(&self.model_provider_update_waiting);
            let mut lock = Box::pin(lock.lock_owned());
            let mut notified = false;
            return Some(
                std::future::poll_fn(move |cx| {
                    match std::future::Future::poll(lock.as_mut(), cx) {
                        std::task::Poll::Pending => {
                            if !notified {
                                waiting.notify_one();
                                notified = true;
                            }
                            std::task::Poll::Pending
                        }
                        std::task::Poll::Ready(guard) => std::task::Poll::Ready(guard),
                    }
                })
                .await,
            );
        }
        #[cfg(not(test))]
        Some(lock.lock_owned().await)
    }

    #[cfg(test)]
    pub(crate) fn model_provider_update_waiting(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.model_provider_update_waiting)
    }

    /// Lock a session's Agent for a prompt's final authorization.
    #[cfg(not(test))]
    pub(crate) async fn lock_agent_for_prompt<'a>(
        &self,
        agent: &'a Mutex<Agent>,
    ) -> tokio::sync::MutexGuard<'a, Agent> {
        agent.lock().await
    }

    /// Lock a session's Agent for a prompt's final authorization. The first
    /// time the lock is contended it notifies [`Self::agent_lock_waiting`],
    /// so a test can change policy while the prompt waits here.
    #[cfg(test)]
    pub(crate) async fn lock_agent_for_prompt<'a>(
        &self,
        agent: &'a Mutex<Agent>,
    ) -> tokio::sync::MutexGuard<'a, Agent> {
        let waiting = Arc::clone(&self.agent_lock_waiting);
        let mut lock = std::pin::pin!(agent.lock());
        let mut notified = false;
        std::future::poll_fn(
            move |cx| match std::future::Future::poll(lock.as_mut(), cx) {
                std::task::Poll::Pending => {
                    if !notified {
                        waiting.notify_one();
                        notified = true;
                    }
                    std::task::Poll::Pending
                }
                ready => ready,
            },
        )
        .await
    }

    #[cfg(test)]
    pub(crate) fn agent_lock_waiting(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.agent_lock_waiting)
    }

    #[cfg(test)]
    pub(crate) fn pending_generation_waiting(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.pending_generation_waiting)
    }

    /// Await confirmation of a session's provisional binding, waiting at most
    /// `timeout`.
    ///
    /// Returns immediately for the steady state — a session with no pending
    /// generation, which is every session except one being reconciled after a
    /// contended ACP rehydration. Otherwise it parks on the notifier the
    /// reconciliation task will fire, so the caller observes one coherent
    /// provider/resolver/limits generation instead of dispatching through the
    /// construction-time binding while canonical config has moved on.
    ///
    /// Returns the generation the wait resolved against. Callers holding a
    /// cached `Agent` must compare it with the generation they captured and
    /// re-look-up on a mismatch: waiting says nothing about WHICH instance now
    /// answers to this ID.
    ///
    /// Keyed on `(id, generation)`, not `id` alone. A same-ID replacement
    /// installs its own marker, so an ID-only re-check would observe the
    /// successor's marker as "still pending" and then park on the predecessor's
    /// notifier — which nobody fires again, stranding the waiter until timeout
    /// even though the successor converged. On replacement this returns the new
    /// generation immediately rather than waiting on an orphaned marker.
    ///
    /// A missing session is `Ok(None)`, not an error: absence is the caller's
    /// own lookup to report, and every call site here already handles it.
    /// `Err(Timeout)` should surface as a retryable busy error rather than
    /// proceeding on the provisional binding.
    pub(crate) async fn await_pending_generation(
        &self,
        id: &str,
        timeout: std::time::Duration,
    ) -> Result<Option<u64>, WaitForProviderUpdateError> {
        let Some((pending, generation)) = self.sessions.lock().await.get(id).and_then(|session| {
            session
                .pending_generation
                .as_ref()
                .map(|p| (Arc::clone(p), session.generation))
        }) else {
            return Ok(None);
        };
        // Register interest BEFORE re-checking, so a reconciliation that
        // completes between the lookup above and the wait below cannot leave
        // this caller parked on a notifier nobody will fire again.
        let notified = pending.notified();
        tokio::pin!(notified);
        // Re-check keyed on the SAME generation we cloned the marker from.
        // An ID-only check would see a same-ID replacement's marker as "still
        // pending" and then park on the predecessor's notifier, which nobody
        // fires again. On replacement return the new generation immediately.
        let current = self.sessions.lock().await;
        match current.get(id) {
            None => return Ok(None),
            Some(session) if session.generation != generation => {
                return Ok(Some(session.generation));
            }
            Some(session) if session.pending_generation.is_none() => return Ok(Some(generation)),
            Some(_) => {}
        }
        drop(current);
        #[cfg(test)]
        self.pending_generation_waiting.notify_one();
        tokio::time::timeout(timeout, notified)
            .await
            .map_err(|_| WaitForProviderUpdateError::Timeout)?;
        // Return the generation we converged on, which may have changed again.
        Ok(self
            .sessions
            .lock()
            .await
            .get(id)
            .map(|session| session.generation))
    }

    /// Confirm a session's binding and wake everyone awaiting it.
    ///
    /// Called only after a committed binding is published. Failed repair keeps
    /// the marker in place so prompt/configure callers cannot observe a mixed
    /// provider/config generation; a later successful ordinary refresh clears
    /// it for this exact session generation.
    pub(crate) async fn clear_pending_generation(&self, id: &str, expected_generation: u64) {
        let notify = {
            let mut sessions = self.sessions.lock().await;
            match sessions.get_mut(id) {
                Some(session) if session.generation == expected_generation => {
                    session.pending_generation.take()
                }
                None => None,
                Some(_) => None,
            }
        };
        if let Some(notify) = notify {
            notify.notify_waiters();
        }
    }

    /// Whether this session still waits for its first confirmed binding.
    pub(super) async fn generation_is_pending(&self, id: &str) -> bool {
        let sessions = self.sessions.lock().await;
        sessions
            .get(id)
            .is_some_and(|session| session.pending_generation.is_some())
    }

    /// The turn that is past provider admission. A direct writer keeps this
    /// handle until publication, so a turn that ends meanwhile still counts.
    pub(super) async fn admitted_provider_turn(&self, id: &str) -> Option<Arc<()>> {
        let sessions = self.sessions.lock().await;
        sessions.get(id)?.admitted_provider_turn.upgrade()
    }

    /// Serialize prompt admission with a direct agent edit through publication.
    pub(super) async fn lock_provider_admission(
        &self,
        id: &str,
        timeout: std::time::Duration,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, WaitForProviderUpdateError> {
        let gate = self
            .sessions
            .lock()
            .await
            .get(id)
            .map(|session| Arc::clone(&session.provider_admission))
            .ok_or(WaitForProviderUpdateError::SessionNotFound)?;
        self.acquire_provider_guard(gate, timeout).await
    }

    /// The direct writer holds this session's admission gate and the config
    /// writer lock. The turn-long guard can also belong to a prompt still
    /// waiting for admission, which cannot have chosen a model yet.
    pub(super) async fn publish_agent_provider(
        &self,
        id: &str,
        generation: u64,
        update: ModelProviderUpdate,
        authority: &LiveConfigAuthority,
        revision: zeroclaw_config::live::ConfigRevision,
        paths: Vec<Vec<String>>,
    ) {
        #[cfg(test)]
        let done = self.wait_test_gate().await;
        self.with_session_effect(id, |session| {
            let Some(session) = session.filter(|s| s.generation == generation) else {
                authority.complete_application(
                    revision,
                    &ConfigApplicationTarget::Session {
                        id: id.to_owned(),
                        generation,
                    },
                    &paths,
                    false,
                );
                return;
            };
            let idle = Arc::clone(&session.model_provider_update).try_lock_owned();
            let mut revisions = std::collections::BTreeMap::new();
            let mut during_turn = session.admitted_provider_turn.upgrade().is_some();
            if let Some(previous) = session.next_provider.take() {
                if previous.update.model_provider_name == update.model_provider_name {
                    during_turn |= previous.during_turn;
                }
                // Keep every earlier edit until a binding is installed.
                // The primary can change again before that, and only the
                // installed one tells which settings were used.
                revisions = previous.receipts.revisions;
            }
            // The authority already replaced the record for each changed
            // path. An unchanged write leaves its original receipt intact.
            revisions.extend(paths.into_iter().map(|path| (path, revision)));
            session.next_provider = Some(Box::new(PendingProvider {
                update,
                receipts: PendingReceipts {
                    authority: authority.clone(),
                    revisions,
                },
                during_turn,
            }));
            // Try only, and build nothing. The retained config commit may wait
            // for neither a streaming Agent nor a turn's choice.
            if idle.is_ok()
                && let Ok(mut agent) = Arc::clone(&session.agent).try_lock_owned()
            {
                session.install_next_provider(id, &mut agent, None);
            }
        })
        .await;
        #[cfg(test)]
        self.signal_test_gate_done(done);
    }

    /// Retire the turn guard and consume any waiting binding.
    pub(super) async fn finish_provider_turn(
        &self,
        id: &str,
        turn: tokio::sync::OwnedMutexGuard<()>,
    ) {
        // Join a direct writer that is publishing the next binding. Trying
        // once can miss a writer that already observed our turn guard but
        // has not yet dropped its admission gate. On timeout the next
        // admission still owns delivery, just as after a cancelled handler.
        let Ok(_admission) = self
            .lock_provider_admission(id, std::time::Duration::from_secs(3))
            .await
        else {
            return;
        };
        // The admission gate keeps another edit out until the binding is
        // installed, so none can miss this idle boundary.
        let is_current = |session: &RpcSession| {
            Arc::ptr_eq(
                tokio::sync::OwnedMutexGuard::mutex(&turn),
                &session.model_provider_update,
            )
        };
        // Try only. Prompt admission is the fallback when the previous turn
        // was aborted or a different reader is active.
        let agent = self
            .with_session_effect(id, |session| {
                let session = session.filter(|session| is_current(session))?;
                Arc::clone(&session.agent).try_lock_owned().ok()
            })
            .await;
        let Some(mut agent) = agent else {
            return;
        };
        let Ok(turn_choice) = self.rebuild_turn_choice(id, &mut agent).await else {
            return;
        };
        self.with_session_effect(id, |session| {
            if let Some(session) = session.filter(|session| is_current(session)) {
                session.install_next_provider(id, &mut agent, turn_choice);
            }
        })
        .await;
    }

    /// Rebuild the model the last turn chose from the latest saved config when
    /// an edit waited for that turn. The caller holds the Agent and the
    /// admission gate until it installs the result.
    ///
    /// Building a provider can take seconds, for example to refresh a token.
    /// It must happen before the session map is locked for the installation,
    /// and never inside a config commit.
    ///
    /// On an error the edit and the choice both wait for the next attempt. No
    /// turn may start before that succeeds, because it would use the connection
    /// that the edit replaced.
    pub(super) async fn rebuild_turn_choice(
        &self,
        id: &str,
        agent: &mut Agent,
    ) -> Result<Option<ModelProviderUpdate>, String> {
        if !agent.turn_model_switched() {
            return Ok(None);
        }
        let authority = self
            .with_session_effect(id, |session| {
                let session = session.filter(|session| session.turn_choice_waits(agent))?;
                let next = session.next_provider.as_ref()?;
                Some(next.receipts.authority.clone())
            })
            .await;
        let Some(authority) = authority else {
            return Ok(None);
        };
        let (agent_alias, model_provider, model) = agent.attribution_fields();
        let mut failure = None;
        for _ in 0..TURN_CHOICE_ATTEMPTS {
            // The revision comes first. A write between the two reads then looks
            // like one during the build, and only costs another attempt.
            let revision = authority.published_revision();
            let config = Arc::new(authority.snapshot_config());
            let profile = model_provider
                .split_once('.')
                .and_then(|(family, alias)| config.providers.models.find(family, alias));
            if profile.is_none() {
                // The choice goes with its profile. Nothing is left to rebuild
                // it from, so the binding prepared for the agent takes over.
                agent.take_turn_model_switch();
                return Ok(None);
            }
            let choice = (agent_alias.clone(), model_provider.clone(), model.clone());
            let rebuilt = tokio::task::spawn_blocking(move || {
                let (agent_alias, model_provider, model) = choice;
                ModelProviderUpdate::for_turn_choice(config, &agent_alias, &model_provider, &model)
            })
            .await
            .map_err(anyhow::Error::from)
            .flatten();
            if authority.published_revision() != revision {
                // Another write landed, and it can concern this very profile.
                continue;
            }
            match rebuilt {
                Ok(update) => return Ok(Some(update)),
                Err(error) => {
                    failure = Some(zeroclaw_providers::sanitize_api_error(&error.to_string()));
                    break;
                }
            }
        }
        let (refusal, error) = match &failure {
            Some(error) => ("rpc-turn-model-unavailable", error.as_str()),
            // Another write overtook each attempt. The profile can be fine.
            None => ("rpc-turn-model-overtaken", "the config kept changing"),
        };
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "session_id": id,
                    "model_provider": model_provider,
                    "error": error,
                })),
            "Could not rebuild the model this turn selected with the saved provider settings; \
             the session refuses prompts until that works or another model is chosen"
        );
        Err(crate::i18n::get_required_cli_string_with_args(
            refusal,
            &[("profile", &model_provider), ("error", error)],
        ))
    }

    /// Hold this guard for the turn to exclude profile, batch, route and
    /// explicit session changes. Direct edits use the shorter admission gate.
    ///
    /// Returns `Err` if the session no longer exists, or if the lock is not
    /// released within `timeout`.  The caller should surface the timeout as a
    /// retryable error rather than proceeding with a potentially stale resolver.
    pub(crate) async fn lock_model_provider_update_with_timeout(
        &self,
        id: &str,
        timeout: std::time::Duration,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, WaitForProviderUpdateError> {
        let lock = self
            .sessions
            .lock()
            .await
            .get(id)
            .map(|session| Arc::clone(&session.model_provider_update))
            .ok_or(WaitForProviderUpdateError::SessionNotFound)?;

        self.acquire_provider_guard(lock, timeout).await
    }

    async fn acquire_provider_guard(
        &self,
        lock: Arc<Mutex<()>>,
        timeout: std::time::Duration,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, WaitForProviderUpdateError> {
        #[cfg(test)]
        let acquire = {
            let waiting = Arc::clone(&self.model_provider_update_waiting);
            let mut lock = Box::pin(lock.lock_owned());
            let mut notified = false;
            std::future::poll_fn(
                move |cx| match std::future::Future::poll(lock.as_mut(), cx) {
                    std::task::Poll::Pending => {
                        if !notified {
                            waiting.notify_one();
                            notified = true;
                        }
                        std::task::Poll::Pending
                    }
                    std::task::Poll::Ready(guard) => std::task::Poll::Ready(guard),
                },
            )
        };
        #[cfg(not(test))]
        let acquire = lock.lock_owned();

        tokio::time::timeout(timeout, acquire)
            .await
            .map_err(|_| WaitForProviderUpdateError::Timeout)
    }

    /// Return the current generation for the session with `id`, or `None` if
    /// the session is absent. Provider-refresh callers capture this value
    /// before building a provider box and thread it through
    /// `apply_model_provider` so stale work targeting a replaced session
    /// becomes a no-op.
    /// Run a short synchronous effect while the canonical incarnation is held.
    /// Acquire Agent locks before entering; the callback must not await or
    /// recursively acquire the session map.
    pub(crate) async fn with_session_effect<R>(
        &self,
        id: &str,
        effect: impl FnOnce(Option<&mut RpcSession>) -> R,
    ) -> R {
        let mut sessions = self.sessions.lock().await;
        effect(sessions.get_mut(id))
    }

    pub async fn get_generation(&self, id: &str) -> Option<u64> {
        self.sessions.lock().await.get(id).map(|s| s.generation)
    }

    /// Snapshot the live session identity under one map lock.
    pub async fn generation_and_mode(
        &self,
        id: &str,
    ) -> Option<(u64, crate::rpc::types::ChatMode)> {
        self.sessions
            .lock()
            .await
            .get(id)
            .map(|session| (session.generation, session.chat_mode.clone()))
    }

    /// The owning principal and generation of the LIVE incarnation under
    /// `id`, read together under the store lock. Ownership is a property of
    /// one incarnation: an operation that authorized against generation `g`
    /// must find this exact pair again at its admission boundary, or the
    /// record it authorized is not the record it is about to act on.
    pub async fn owner_generation_and_mode(
        &self,
        id: &str,
    ) -> Option<(Option<String>, u64, crate::rpc::types::ChatMode)> {
        self.sessions.lock().await.get(id).map(|s| {
            (
                s.owner_principal_id.clone(),
                s.generation,
                s.chat_mode.clone(),
            )
        })
    }

    /// Return whether `id` still names the captured live incarnation.
    pub async fn matches_generation_and_mode(
        &self,
        id: &str,
        expected: &(u64, crate::rpc::types::ChatMode),
    ) -> bool {
        #[cfg(test)]
        let done = self.wait_test_gate().await;
        let matches = self.sessions.lock().await.get(id).is_some_and(|session| {
            session.generation == expected.0 && session.chat_mode == expected.1
        });
        #[cfg(test)]
        self.signal_test_gate_done(done);
        matches
    }

    /// Await the test-only pause gate before validating a captured session
    /// identity or generation. Returns the
    /// `done` notifier which must be signalled after the generation check
    /// (and any apply attempt) completes so tests don't observe the
    /// successor before the stale work has run its course.
    #[cfg(test)]
    async fn wait_test_gate(&self) -> Option<Arc<tokio::sync::Notify>> {
        let (entered, release, done) = {
            let guard = self.test_gated_op_pause.lock().unwrap();
            match &*guard {
                Some((e, r, d)) => (e.clone(), r.clone(), d.clone()),
                None => return None,
            }
        };
        entered.notify_one();
        release.notified().await;
        Some(done)
    }

    /// Signal the `done` notifier returned by `wait_test_gate`.
    #[cfg(test)]
    fn signal_test_gate_done(&self, done: Option<Arc<tokio::sync::Notify>>) {
        if let Some(d) = done {
            d.notify_one();
        }
    }

    #[cfg(not(test))]
    #[inline(always)]
    async fn wait_test_gate(&self) {}
    #[cfg(not(test))]
    #[inline(always)]
    fn signal_test_gate_done(&self, _done: ()) {}

    /// Install a test-only pause gate at the pre-commit boundary inside
    /// `configure_authorized` and `apply_model_provider`. Returns
    /// `(entered, release, done)`.
    #[cfg(test)]
    pub fn set_test_gated_op_pause(&self) -> GatedOpPause {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let done = Arc::new(tokio::sync::Notify::new());
        *self.test_gated_op_pause.lock().unwrap() = Some((
            Arc::clone(&entered),
            Arc::clone(&release),
            Arc::clone(&done),
        ));
        (entered, release, done)
    }

    #[cfg(test)]
    pub fn clear_test_gated_op_pause(&self) {
        *self.test_gated_op_pause.lock().unwrap() = None;
    }

    /// Pause before restoring and publishing a rehydrated candidate.
    /// Returns `(arrived, release)`.
    #[cfg(test)]
    pub fn set_test_rehydrate_seed_pause(&self) -> RehydrateSeedPause {
        let arrived = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self.test_rehydrate_seed_pause.lock().unwrap() =
            Some((Arc::clone(&arrived), Arc::clone(&release)));
        (arrived, release)
    }

    /// Pause point for [`Self::set_test_rehydrate_seed_pause`]: signals
    /// `arrived` and parks on `release` once. No-op unless the pause is armed.
    #[cfg(test)]
    pub(crate) async fn wait_test_rehydrate_seed_pause(&self) {
        let (arrived, release) = {
            let mut guard = self.test_rehydrate_seed_pause.lock().unwrap();
            match guard.take() {
                Some(gate) => gate,
                None => return,
            }
        };
        arrived.notify_one();
        release.notified().await;
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) async fn wait_test_rehydrate_seed_pause(&self) {}

    #[cfg(test)]
    pub(crate) fn set_test_effect_pause(&self, boundary: &'static str) -> RehydrateSeedPause {
        let pause = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        self.test_effect_pauses
            .lock()
            .unwrap()
            .insert(boundary, pause.clone());
        pause
    }

    #[cfg(test)]
    pub(crate) async fn wait_test_effect_pause(&self, boundary: &'static str) {
        let pause = self.test_effect_pauses.lock().unwrap().remove(boundary);
        if let Some((arrived, release)) = pause {
            arrived.notify_one();
            release.notified().await;
        }
    }

    #[cfg(not(test))]
    pub(crate) async fn wait_test_effect_pause(&self, _boundary: &'static str) {}

    /// Arm a test-only pause for the next incarnation-bound upload commit,
    /// before it takes the session map. Returns `(arrived, release)`.
    #[cfg(test)]
    pub fn set_test_upload_commit_pause(&self) -> RehydrateSeedPause {
        let arrived = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self.test_upload_commit_pause.lock().unwrap() =
            Some((Arc::clone(&arrived), Arc::clone(&release)));
        (arrived, release)
    }

    #[cfg(test)]
    async fn wait_test_upload_commit_pause(&self) {
        let pause = self.test_upload_commit_pause.lock().unwrap().take();
        if let Some((arrived, release)) = pause {
            arrived.notify_one();
            release.notified().await;
        }
    }

    #[cfg(not(test))]
    #[inline(always)]
    async fn wait_test_upload_commit_pause(&self) {}

    /// Arm a test-only hook for the next upload commit, run between its final
    /// authority check and its write.
    #[cfg(test)]
    pub fn set_test_upload_effect_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *self.test_upload_effect_hook.lock().unwrap() = Some(Box::new(hook));
    }

    /// Run the hook armed by [`Self::set_test_upload_effect_hook`], if any.
    #[cfg(test)]
    pub(crate) fn run_test_upload_effect_hook(&self) {
        let hook = self.test_upload_effect_hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) fn run_test_upload_effect_hook(&self) {}

    /// Arm a test-only hook for the next upload commit, run right after its
    /// write and index insert, before it releases the authority lease.
    #[cfg(test)]
    pub fn set_test_upload_written_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *self.test_upload_written_hook.lock().unwrap() = Some(Box::new(hook));
    }

    /// Run the hook armed by [`Self::set_test_upload_written_hook`], if any.
    #[cfg(test)]
    pub(crate) fn run_test_upload_written_hook(&self) {
        let hook = self.test_upload_written_hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) fn run_test_upload_written_hook(&self) {}

    pub async fn touch(&self, id: &str) {
        if let Some(s) = self.sessions.lock().await.get_mut(id) {
            s.last_active = Instant::now();
        }
    }

    pub async fn set_overrides(
        &self,
        id: &str,
        patch: SessionOverrides,
    ) -> Option<SessionOverrides> {
        let explicit_model_selection = patch.model.is_some() || patch.model_provider.is_some();
        let merged = self.preview_overrides(id, &patch).await?;
        let mut sessions = self.sessions.lock().await;
        let session = sessions.get_mut(id)?;
        session.overrides = merged.clone();
        // Apply to agent immediately.
        let overrides = session.overrides.clone();
        let agent = session.agent.clone();
        drop(sessions);
        let mut guard = agent.lock().await;
        if let Some(ref m) = overrides.model {
            guard.set_model_name(m.clone());
        }
        if explicit_model_selection {
            guard.disable_automatic_model_routing();
        }
        if overrides.temperature.is_some() {
            guard.set_temperature(overrides.temperature);
        }
        Some(overrides)
    }

    /// Commit a prepared configure operation after the Agent and canonical
    /// incarnation are locked. The caller's authority guard spans every
    /// mutation; no await separates the override and provider publications.
    /// Returns `None` if the session is absent or was replaced under the same
    /// ID: the caller captured a stale generation and the work is discarded.
    ///
    /// `explicit_model_selection` is whether the request itself named a model
    /// or provider; such a choice turns off automatic model routing.
    pub(crate) async fn configure_authorized<G, E>(
        &self,
        id: &str,
        generation: u64,
        merged: SessionOverrides,
        explicit_model_selection: bool,
        update: Option<ModelProviderUpdate>,
        authorize: impl FnOnce(&RpcSession) -> Result<G, E>,
    ) -> Result<Option<SessionOverrides>, E> {
        let done = self.wait_test_gate().await;
        let result = async {
            let Some(agent) = self.get_agent(id).await else {
                return Ok(None);
            };
            // Agent -> session map matches the other live effect boundaries.
            let mut guard = agent.lock().await;
            self.with_session_effect(id, |session| {
                let Some(session) = session else {
                    return Ok(None);
                };
                if session.generation != generation || !Arc::ptr_eq(&agent, &session.agent) {
                    return Ok(None);
                }
                let _authority = authorize(session)?;
                session.overrides = merged.clone();
                if let Some(model) = &merged.model {
                    guard.set_model_name(model.clone());
                }
                if explicit_model_selection {
                    guard.disable_automatic_model_routing();
                }
                if merged.temperature.is_some() {
                    guard.set_temperature(merged.temperature);
                }
                // Without one, any waiting binding stays for the next prompt.
                if let Some(update) = update {
                    session.replace_next_provider(id, &mut guard, update);
                }
                Ok(Some(merged))
            })
            .await
        }
        .await;
        self.signal_test_gate_done(done);
        result
    }

    pub async fn preview_overrides(
        &self,
        id: &str,
        patch: &SessionOverrides,
    ) -> Option<SessionOverrides> {
        let sessions = self.sessions.lock().await;
        let session = sessions.get(id)?;
        let mut merged = session.overrides.clone();
        if let Some(ref m) = patch.model {
            merged.model = Some(m.clone());
        }
        if let Some(ref p) = patch.model_provider {
            merged.model_provider = Some(p.clone());
            // A provider switch without an explicit model must not carry the
            // previous provider's model forward (e.g. switching to an Ollama
            // alias while a Claude model override lingers). Clear it so the
            // dispatcher resolves the new alias's configured model.
            if patch.model.is_none() {
                merged.model = None;
            }
        }
        if let Some(t) = patch.temperature {
            merged.temperature = Some(t);
        }
        Some(merged)
    }

    /// Swap a freshly built `ModelProvider` box (and its name) onto the
    /// session's agent. Called by the dispatcher after it constructs the
    /// box from config, keeping model_provider-build logic out of the store.
    /// The route resolver is installed in the SAME state transition as the
    /// provider box: it holds the hint→route table bound to that provider set,
    /// so leaving the old resolver would resolve routed hints through the
    /// previous provider while the new box serves the call.
    /// `config_generation` is the `Arc<Config>` the caller built this provider
    /// box and resolver FROM. It is published onto the agent in the same state
    /// transition, so a later explicit `model_switch` rebuilds dispatch from
    /// that generation rather than the agent's construction-time snapshot, and
    /// `context_limits_for_route` reports capacity and budget from it too.
    /// Passing a generation the box was not built from reintroduces the
    /// mixed-generation split this parameter exists to close.
    ///
    /// `generation` is the orthogonal SESSION-identity fence: it must match the
    /// session's current generation (captured before the caller built the
    /// provider box). If the session was replaced under the same ID — e.g. by
    /// a cross-mode `session/new` replacement or ACP rehydration — while the
    /// provider was being built, the generations won't match and this call
    /// becomes a no-op (returns `false`). `config_generation` answers "which
    /// config was this built from"; `generation` answers "is this still the
    /// same session". Live same-ID `session/new` requests resume the existing
    /// incarnation rather than replacing it.
    ///
    /// When `temperature` is `Some(v)`, the captured agent's temperature is
    /// set to `v` (which may be `None`, clearing a prior profile temperature).
    /// When `temperature` is `None`, the agent's temperature is left unchanged
    /// — used by `session/configure` where temperature is already committed
    /// via `configure_authorized`.
    ///
    /// `multimodal_config` must be the same `[multimodal]` policy snapshot the
    /// caller built the provider box from, so the agent-side preparation pass
    /// and the provider boundary stay on one policy after a live refresh.
    pub(crate) async fn apply_model_provider(
        &self,
        id: &str,
        generation: u64,
        update: ModelProviderUpdate,
    ) -> bool {
        let done = self.wait_test_gate().await;
        let agent = {
            let sessions = self.sessions.lock().await;
            match sessions.get(id) {
                Some(s) if s.generation == generation => s.agent.clone(),
                Some(_) => {
                    self.signal_test_gate_done(done);
                    return false;
                }
                None => {
                    self.signal_test_gate_done(done);
                    return false;
                }
            }
        };
        let mut guard = agent.lock().await;
        let applied = self
            .with_session_effect(id, |session| {
                let Some(session) = session.filter(|s| s.generation == generation) else {
                    return false;
                };
                session.replace_next_provider(id, &mut guard, update);
                true
            })
            .await;
        self.signal_test_gate_done(done);
        applied
    }

    /// Rewrite a session's in-memory `model_provider` override to a new
    /// reference. `SessionOverrides` is transient session state rather than
    /// config, so a provider alias rename does not reach it through the
    /// config cascade. Without this migration the override would keep naming
    /// an alias that no longer exists, and the next resolution would fall
    /// back to compatibility values or fail while rebuilding the old
    /// reference. Called from the live-refresh publication step while that
    /// session's `model_provider_update` guard is held.
    ///
    /// `generation` must match the session's current generation (same
    /// contract as `apply_model_provider`). A same-ID successor inserted
    /// by `session/new` or ACP rehydration while this refresh was in flight
    /// would have a different generation, and the migration must be rejected
    /// for it: the successor never requested an alias rename, and a stale
    /// refresh must not write its override. Returns `true` when the migration
    /// applied, `false` when the session was absent or its generation did not
    /// match.
    pub async fn migrate_model_provider_override(
        &self,
        id: &str,
        generation: u64,
        new_ref: String,
    ) -> bool {
        let mut sessions = self.sessions.lock().await;
        match sessions.get_mut(id) {
            Some(session) if session.generation == generation => {
                session.overrides.model_provider = Some(new_ref);
                true
            }
            _ => false,
        }
    }

    pub async fn get_overrides(&self, id: &str) -> Option<SessionOverrides> {
        self.sessions
            .lock()
            .await
            .get(id)
            .map(|s| s.overrides.clone())
    }

    /// Run `f` on the upload index of the live session `session_id`, holding
    /// the session map for the whole call. `None`, without calling `f`, when
    /// no live session has that id.
    ///
    /// `f` is synchronous, so the dedup lookup, the file write it guards, and
    /// the index insert happen with no session change in between.
    pub async fn with_session_uploads<R>(
        &self,
        session_id: &str,
        f: impl FnOnce(&mut HashMap<String, UploadEntry>) -> R,
    ) -> Option<R> {
        let mut sessions = self.sessions.lock().await;
        let session = sessions.get_mut(session_id)?;
        Some(f(&mut session.uploads))
    }

    /// [`Self::with_session_uploads`] for one exact incarnation: `f` runs
    /// only while `session_id` still names the live session of `generation`
    /// owned by `owner`. A session closed or deleted, recreated under the same
    /// id, or re-owned since the caller resolved it yields `None` and `f` is
    /// not called.
    pub async fn with_incarnation_uploads<R>(
        &self,
        session_id: &str,
        generation: u64,
        owner: Option<&str>,
        f: impl FnOnce(&mut HashMap<String, UploadEntry>) -> R,
    ) -> Option<R> {
        self.wait_test_upload_commit_pause().await;
        let mut sessions = self.sessions.lock().await;
        let session = sessions
            .get_mut(session_id)
            .filter(|s| s.generation == generation && s.owner_principal_id.as_deref() == owner)?;
        Some(f(&mut session.uploads))
    }

    /// The live incarnation of `session_id`, read in one snapshot: its
    /// generation, owning principal, and agent alias. `None` if no live
    /// session has that id.
    pub async fn live_incarnation(
        &self,
        session_id: &str,
    ) -> Option<(u64, Option<String>, String)> {
        self.sessions.lock().await.get(session_id).map(|s| {
            (
                s.generation,
                s.owner_principal_id.clone(),
                s.agent_alias.clone(),
            )
        })
    }

    /// Get the workspace directory for a session.
    pub async fn get_workspace_dir(&self, session_id: &str) -> Option<String> {
        self.sessions
            .lock()
            .await
            .get(session_id)
            .map(|s| s.workspace_dir.clone())
    }

    /// Get the agent alias bound to a session, if known. Used by the
    /// dispatcher to route uploads to the agent's own workspace dir
    /// rather than to the user's session cwd (which is often a git
    /// repo we shouldn't be writing into).
    pub async fn get_agent_alias(&self, session_id: &str) -> Option<String> {
        self.sessions
            .lock()
            .await
            .get(session_id)
            .map(|s| s.agent_alias.clone())
    }

    pub async fn seed_history(&self, id: &str, msgs: &[zeroclaw_api::model_provider::ChatMessage]) {
        let _ = self.seed_history_with_event(id, msgs).await;
    }

    /// Acquire the Agent before the map, then verify the captured incarnation.
    /// Never retain the map while waiting for an Agent: prompt admission and
    /// deferred channel installation need that same map while holding the Agent.
    async fn with_current_agent<R>(
        &self,
        id: &str,
        effect: impl FnOnce(&mut Agent) -> R,
    ) -> Option<R> {
        let (generation, agent) = {
            let sessions = self.sessions.lock().await;
            let session = sessions.get(id)?;
            (session.generation, Arc::clone(&session.agent))
        };
        let mut guard = agent.lock().await;
        let sessions = self.sessions.lock().await;
        let session = sessions.get(id)?;
        if session.generation != generation || !Arc::ptr_eq(&session.agent, &agent) {
            return None;
        }
        Some(effect(&mut guard))
    }

    /// Whether the current incarnation starts with the synthetic trim breadcrumb.
    pub async fn history_has_trim_breadcrumb(&self, id: &str) -> Option<bool> {
        self.with_current_agent(id, |agent| agent.history_has_trim_breadcrumb())
            .await
    }

    /// Restore canonical breadcrumb provenance, unless the incarnation changed.
    pub async fn set_history_has_trim_breadcrumb(&self, id: &str, present: bool) {
        self.with_current_agent(id, |agent| agent.set_history_has_trim_breadcrumb(present))
            .await;
    }

    pub async fn seed_history_with_event(
        &self,
        id: &str,
        msgs: &[zeroclaw_api::model_provider::ChatMessage],
    ) -> Option<TurnEvent> {
        self.with_current_agent(id, |agent| agent.seed_history_with_event(msgs))
            .await
            .flatten()
    }

    /// Replace the session's execution plan wholesale (TodoWrite
    /// whole-list semantics). No-op if the session is unknown.
    pub async fn set_plan(&self, id: &str, entries: Vec<PlanEntry>) {
        if let Some(s) = self.sessions.lock().await.get_mut(id) {
            s.plan = entries;
        }
    }

    /// Current stored plan for a session. `None` if the session is
    /// unknown; `Some(empty)` if the session exists with no/cleared plan.
    pub async fn get_plan(&self, id: &str) -> Option<Vec<PlanEntry>> {
        self.sessions.lock().await.get(id).map(|s| s.plan.clone())
    }

    /// Current active ACP plan-persistence failure for the matching live
    /// session generation, or `None` if healthy, absent, or superseded.
    pub async fn get_plan_persistence_failure(
        &self,
        id: &str,
        expected_generation: u64,
    ) -> Option<zeroclaw_rpc_proto::types::PlanPersistenceOperation> {
        self.sessions
            .lock()
            .await
            .get(id)
            .filter(|s| s.generation == expected_generation)
            .and_then(|s| s.plan_persistence_failure)
    }

    /// Record an active ACP plan-persistence failure on the matching live
    /// session generation. Returns `true` when the recorded operation changed
    /// (allowing consecutive write-failure notices to deduplicate), or `false`
    /// when the same failure was already active or the session is absent or
    /// superseded.
    pub async fn set_plan_persistence_failure(
        &self,
        id: &str,
        expected_generation: u64,
        operation: zeroclaw_rpc_proto::types::PlanPersistenceOperation,
    ) -> bool {
        let mut sessions = self.sessions.lock().await;
        let Some(session) = sessions
            .get_mut(id)
            .filter(|s| s.generation == expected_generation)
        else {
            return false;
        };
        let previous = session.plan_persistence_failure.replace(operation);
        previous != Some(operation)
    }

    /// Clear any active ACP plan-persistence failure on the matching live
    /// session generation. No-op if the session is absent or superseded.
    pub async fn clear_plan_persistence_failure(&self, id: &str, expected_generation: u64) -> bool {
        let mut sessions = self.sessions.lock().await;
        let Some(session) = sessions
            .get_mut(id)
            .filter(|s| s.generation == expected_generation)
        else {
            return false;
        };
        session.plan_persistence_failure.take().is_some()
    }

    pub async fn seed_conversation_history(
        &self,
        id: &str,
        msgs: Vec<zeroclaw_api::model_provider::ConversationMessage>,
    ) {
        let _ = self.seed_conversation_history_with_event(id, msgs).await;
    }

    pub async fn seed_conversation_history_with_event(
        &self,
        id: &str,
        msgs: Vec<zeroclaw_api::model_provider::ConversationMessage>,
    ) -> Option<TurnEvent> {
        self.with_current_agent(id, |agent| agent.seed_conversation_history_with_event(msgs))
            .await
            .flatten()
    }

    pub async fn chat_mode(&self, id: &str) -> Option<crate::rpc::types::ChatMode> {
        self.sessions
            .lock()
            .await
            .get(id)
            .map(|s| s.chat_mode.clone())
    }

    pub async fn history_len(&self, id: &str) -> Option<usize> {
        self.with_current_agent(id, |agent| agent.history().len())
            .await
    }

    pub async fn remove(&self, id: &str) -> bool {
        if let Some((_, _, token)) = self
            .cancel_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
        {
            self.record_cancel_cause(id, CancelCause::SessionRemoved);
            token.cancel();
        }
        let (removed, pending) = self
            .sessions
            .lock()
            .await
            .remove(id)
            .map_or((false, None), |session| (true, session.pending_generation));
        if let Some(notify) = pending {
            notify.notify_waiters();
        }
        removed
    }

    /// Remove the live incarnation under `id` only if it is still the one
    /// with `generation`. A successor installed under the same id after the
    /// caller authorized its predecessor is left untouched, and the caller
    /// learns the removal did not happen.
    ///
    /// Cancels the live turn owned by the removed incarnation. Callers that
    /// only want to roll back a freshly installed session that has never
    /// started a turn can rely on the generation guard alone: a successor is
    /// only removed when its generation matches, and an in-flight turn token
    /// for a never-started session does not exist.
    pub async fn remove_generation(&self, id: &str, generation: u64) -> bool {
        match self
            .remove_generation_authorized(id, generation, |_| Ok::<_, std::convert::Infallible>(()))
            .await
        {
            Ok(result) => result,
            Err(never) => match never {},
        }
    }

    pub(crate) async fn remove_generation_authorized<G, E>(
        &self,
        id: &str,
        generation: u64,
        authorize: impl FnOnce(Option<&str>) -> Result<G, E>,
    ) -> Result<bool, E> {
        self.remove_generation_bound_authorized(id, generation, None, |_| {}, authorize)
            .await
    }

    /// Settle only the prepared agent and owner, with its channel effect and
    /// token/session removal under the same incarnation lock.
    pub(crate) async fn remove_generation_bound_authorized<G, E>(
        &self,
        id: &str,
        generation: u64,
        expected: Option<(&Arc<Mutex<Agent>>, Option<&str>)>,
        before_remove: impl FnOnce(&RpcSession),
        authorize: impl FnOnce(Option<&str>) -> Result<G, E>,
    ) -> Result<bool, E> {
        let mut sessions = self.sessions.lock().await;
        let Some(session) = sessions.get(id).filter(|s| {
            s.generation == generation
                && expected.is_none_or(|(agent, owner)| {
                    Arc::ptr_eq(&s.agent, agent) && s.owner_principal_id.as_deref() == owner
                })
        }) else {
            return Ok(false);
        };
        let mut tokens = self.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner());
        let mut causes = self.cancel_causes.lock().unwrap_or_else(|e| e.into_inner());
        let _authority = authorize(session.owner_principal_id.as_deref())?;
        before_remove(session);
        if tokens
            .get(id)
            .is_some_and(|(_, bound, _)| *bound == Some(generation))
            && let Some((_, _, token)) = tokens.remove(id)
        {
            causes.insert(id.to_string(), CancelCause::SessionRemoved);
            token.cancel();
        }
        let pending = sessions
            .remove(id)
            .and_then(|session| session.pending_generation);
        if let Some(notify) = pending {
            notify.notify_waiters();
        }
        Ok(true)
    }

    /// Remove a live-only predecessor while the caller holds the durable
    /// absence reservation. A contended live lock leaves every map untouched.
    pub(crate) fn try_remove_generation_bound(
        &self,
        id: &str,
        generation: u64,
        agent: &Arc<Mutex<Agent>>,
        expected_owner: Option<&str>,
    ) -> std::io::Result<bool> {
        let busy = || std::io::Error::from(std::io::ErrorKind::WouldBlock);
        let mut sessions = self.sessions.try_lock().map_err(|_| busy())?;
        if !sessions.get(id).is_some_and(|session| {
            session.generation == generation
                && Arc::ptr_eq(&session.agent, agent)
                && session.owner_principal_id.as_deref() == expected_owner
        }) {
            return Ok(false);
        }
        let mut tokens = match self.cancel_tokens.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Err(busy()),
        };
        let mut causes = match self.cancel_causes.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Err(busy()),
        };
        if tokens
            .get(id)
            .is_some_and(|(_, bound, _)| *bound == Some(generation))
            && let Some((_, _, token)) = tokens.remove(id)
        {
            causes.insert(id.to_string(), CancelCause::SessionRemoved);
            token.cancel();
        }
        let removed = sessions
            .remove(id)
            .expect("validated under the session lock");
        drop(causes);
        drop(tokens);
        drop(sessions);
        if let Some(notify) = removed.pending_generation {
            notify.notify_waiters();
        }
        Ok(true)
    }

    pub async fn evict_same_mode_sibling(
        &self,
        tui_id: &str,
        chat_mode: &crate::rpc::types::ChatMode,
        except_id: &str,
    ) -> Vec<(String, String)> {
        let in_flight: std::collections::HashSet<String> = self
            .cancel_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        let mut sessions = self.sessions.lock().await;
        let victims: Vec<String> = sessions
            .iter()
            .filter(|(key, s)| {
                key.as_str() != except_id
                    && s.owner_tui_id() == Some(tui_id)
                    && &s.chat_mode == chat_mode
                    && !in_flight.contains(key.as_str())
            })
            .map(|(key, _)| key.clone())
            .collect();
        let mut evicted = Vec::with_capacity(victims.len());
        let mut pending = Vec::new();
        for key in victims {
            if let Some(s) = sessions.remove(&key) {
                if let Some(notify) = s.pending_generation {
                    pending.push(notify);
                }
                evicted.push((key, s.agent_alias));
            }
        }
        drop(sessions);
        for notify in pending {
            notify.notify_waiters();
        }
        evicted
    }

    /// Read the `owner_tui_id` stamp from a session. Returns `None` if the
    /// session doesn't exist, `Some(None)` if it exists but is unowned (e.g.
    /// created by an anonymous connection), `Some(Some(id))` if owned by `id`.
    pub async fn session_owner_tui_id(&self, session_id: &str) -> Option<Option<String>> {
        let sessions = self.sessions.lock().await;
        sessions
            .get(session_id)
            .map(|s| s.owner_tui_id().map(str::to_owned))
    }

    /// Read the owning-principal stamp from a LIVE session. Same tri-state
    /// contract as [`Self::session_owner_tui_id`].
    pub async fn session_owner_principal(&self, session_id: &str) -> Option<Option<String>> {
        let sessions = self.sessions.lock().await;
        sessions
            .get(session_id)
            .map(|s| s.owner_principal_id.clone())
    }

    /// Capture the incarnation and owner checked by a session-scoped request.
    /// Callers that wait on another ordering boundary can compare this with a
    /// later snapshot so an authorized request cannot act on a same-ID
    /// successor.
    pub async fn session_access_snapshot(&self, session_id: &str) -> Option<(u64, Option<String>)> {
        let sessions = self.sessions.lock().await;
        sessions.get(session_id).map(|session| {
            (
                session.generation,
                session.owner_tui_id().map(str::to_owned),
            )
        })
    }

    pub async fn list_ids(&self) -> Vec<String> {
        self.sessions.lock().await.keys().cloned().collect()
    }

    /// Keep incarnation retirement and its ledger projection under the same
    /// map guard. The closure must not await or acquire this map again.
    pub(crate) async fn with_current_sessions<R>(
        &self,
        read: impl FnOnce(&HashMap<String, RpcSession>) -> R,
    ) -> R {
        let sessions = self.sessions.lock().await;
        read(&sessions)
    }

    /// Every live session that has an owning TUI identity.
    pub async fn owned_sessions(&self) -> Vec<OwnedSession> {
        self.sessions
            .lock()
            .await
            .iter()
            .filter_map(|(id, session)| Self::owned(id, session))
            .collect()
    }

    /// Remove the live session `expected.id` for orphan retirement, only if it
    /// is still exactly the session that was judged: the same incarnation,
    /// owner and last activity, with no turn in flight, and `still_eligible`
    /// still holds. Lock order is session map, then TUI presence: rebinding,
    /// activity and registration cannot land between the final decision and
    /// removal. No await occurs while presence is held. Returns the detached
    /// agent after both guards are released.
    pub(crate) async fn remove_if_unchanged(
        &self,
        expected: &OwnedSession,
        registry: &super::tui_identity::TuiRegistry,
        still_eligible: impl FnOnce(Option<super::tui_identity::TuiDeparture>) -> bool,
    ) -> Option<Arc<Mutex<Agent>>> {
        let mut sessions = self.sessions.lock().await;
        self.wait_test_retirement_removal_pause().await;
        let unchanged = sessions
            .get(&expected.id)
            .and_then(|current| Self::owned(&expected.id, current))
            .is_some_and(|current| current == *expected);
        if !unchanged || self.has_inflight_turn(&expected.id) {
            return None;
        }
        let removed = registry.with_departure(&expected.owner_tui_id, |departure| {
            if !still_eligible(departure) {
                return None;
            }
            #[cfg(test)]
            let mut commit_hook = self.test_retirement_commit_hook.lock().unwrap().take();
            #[cfg(test)]
            if let Some(hook) = commit_hook.as_mut() {
                hook(false);
            }
            let removed = sessions.remove(&expected.id)?;
            #[cfg(test)]
            if let Some(hook) = commit_hook.as_mut() {
                hook(true);
            }
            Some(removed)
        })?;
        drop(sessions);
        if let Some(notify) = removed.pending_generation.as_ref() {
            notify.notify_waiters();
        }
        Some(Arc::clone(&removed.agent))
    }

    /// The live session `id`, if it has an owning TUI identity.
    pub async fn owned_session(&self, id: &str) -> Option<OwnedSession> {
        self.sessions
            .lock()
            .await
            .get(id)
            .and_then(|session| Self::owned(id, session))
    }

    fn owned(id: &str, session: &RpcSession) -> Option<OwnedSession> {
        session.owner_tui_id().map(|owner| OwnedSession {
            id: id.to_string(),
            generation: session.generation,
            owner_tui_id: owner.to_owned(),
            last_active: session.last_active,
        })
    }

    pub async fn list_ids_for_owner(&self, owner_tui_id: &str) -> Vec<String> {
        self.sessions
            .lock()
            .await
            .iter()
            .filter(|(_, session)| session.owner_tui_id() == Some(owner_tui_id))
            .map(|(id, _)| id.clone())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn register_cancel_token(
        &self,
        id: &str,
        token: tokio_util::sync::CancellationToken,
    ) -> u64 {
        let mut tokens = self.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner());
        self.register_cancel_token_locked(&mut tokens, id, None, token)
    }

    #[cfg(test)]
    pub(crate) fn register_cancel_token_for_generation_for_test(
        &self,
        id: &str,
        session_generation: u64,
        token: tokio_util::sync::CancellationToken,
    ) -> u64 {
        let mut tokens = self.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner());
        self.register_cancel_token_locked(&mut tokens, id, Some(session_generation), token)
    }

    fn register_cancel_token_locked(
        &self,
        tokens: &mut HashMap<String, CancelTokenEntry>,
        id: &str,
        session_generation: Option<u64>,
        token: tokio_util::sync::CancellationToken,
    ) -> u64 {
        let generation = self
            .cancel_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .wrapping_add(1);
        if let Some((_, _, stale)) =
            tokens.insert(id.to_string(), (generation, session_generation, token))
        {
            stale.cancel();
        }
        self.cancel_tokens_changed.notify_waiters();
        generation
    }

    /// Complete admission and register its cancellation generation atomically
    /// with respect to cancellation signals. Each poll releases the token lock
    /// before yielding, so queued prompts neither block signals nor replace the
    /// active prompt's token.
    pub(crate) async fn acquire_prompt<'a>(
        &'a self,
        id: &'a str,
        session_generation: Option<u64>,
        token: tokio_util::sync::CancellationToken,
    ) -> Result<
        (
            zeroclaw_infra::session_queue::SessionGuard,
            CancelTokenRegistration<'a>,
        ),
        zeroclaw_infra::session_queue::SessionQueueError,
    > {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let mut admission = std::pin::pin!(self.session_queue.acquire(id));
        poll_fn(|cx| {
            let mut tokens = self.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner());
            let guard = match admission.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(guard)) => guard,
            };
            #[cfg(test)]
            if let Some(hook) = self.test_prompt_admission_hook.lock().unwrap().as_ref() {
                hook();
            }
            let generation = self.register_cancel_token_locked(
                &mut tokens,
                id,
                session_generation,
                token.clone(),
            );
            // Administrative kill is signalled before it waits for this same
            // queue permit.  A queued prompt therefore has no token for the
            // signal to cancel yet; consume the generation-scoped fence as
            // soon as admission publishes the token.  Without this check a
            // killed ACP prompt could start provider execution after the kill
            // handler had already decided to terminate its session.
            let admin_kill_fenced = session_generation.is_some_and(|session_generation| {
                self.admin_kill_fences
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(id)
                    .is_some_and(|fence| fence.session_generation == session_generation)
            });
            let token_for_cancel = token.clone();
            drop(tokens);
            if admin_kill_fenced {
                self.record_cancel_cause(id, CancelCause::AdminKill);
                token_for_cancel.cancel();
            }
            Poll::Ready(Ok((
                guard,
                CancelTokenRegistration {
                    store: self,
                    session_id: id,
                    generation: Some(generation),
                },
            )))
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn wait_test_prompt_registration_pause(&self) {
        let (entered, release) = {
            let guard = self.test_prompt_registration_pause.lock().unwrap();
            match &*guard {
                Some((entered, release)) => (Arc::clone(entered), Arc::clone(release)),
                None => return,
            }
        };
        entered.notify_one();
        release.notified().await;
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) async fn wait_test_prompt_registration_pause(&self) {}

    /// Park a prompt once, right after its final authorization under the
    /// Agent lock and before any effect it gates: the running state, an ACP
    /// turn checkpoint, and the hand-off to the execution task.
    #[cfg(test)]
    pub(crate) async fn wait_test_prompt_execution_pause(&self) {
        let pause = self.test_prompt_execution_pause.lock().unwrap().take();
        if let Some((entered, release)) = pause {
            entered.notify_one();
            release.notified().await;
        }
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) async fn wait_test_prompt_execution_pause(&self) {}

    #[cfg(test)]
    pub(crate) fn set_test_prompt_execution_pause(&self) -> PromptRegistrationPause {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self.test_prompt_execution_pause.lock().unwrap() =
            Some((Arc::clone(&entered), Arc::clone(&release)));
        (entered, release)
    }

    #[cfg(test)]
    pub(crate) fn set_test_prompt_registration_pause(&self) -> PromptRegistrationPause {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self.test_prompt_registration_pause.lock().unwrap() =
            Some((Arc::clone(&entered), Arc::clone(&release)));
        (entered, release)
    }

    #[cfg(test)]
    pub(crate) async fn wait_test_prompt_rehydration_pause(&self) {
        let (entered, release) = {
            let guard = self.test_prompt_rehydration_pause.lock().unwrap();
            match &*guard {
                Some((entered, release)) => (Arc::clone(entered), Arc::clone(release)),
                None => return,
            }
        };
        entered.notify_one();
        release.notified().await;
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) async fn wait_test_prompt_rehydration_pause(&self) {}

    #[cfg(test)]
    pub(crate) fn set_test_prompt_rehydration_pause(&self) -> PromptRehydrationPause {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self.test_prompt_rehydration_pause.lock().unwrap() =
            Some((Arc::clone(&entered), Arc::clone(&release)));
        (entered, release)
    }

    #[cfg(test)]
    pub(crate) async fn wait_test_removal_signal_pause(&self) {
        let (entered, release) = {
            let guard = self.test_removal_signal_pause.lock().unwrap();
            match &*guard {
                Some((entered, release, _)) => (Arc::clone(entered), Arc::clone(release)),
                None => return,
            }
        };
        entered.notify_one();
        release.notified().await;
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) async fn wait_test_removal_signal_pause(&self) {}

    #[cfg(test)]
    pub(crate) fn set_test_removal_signal_pause(&self) -> RemovalSignalPause {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let attempted = Arc::new(tokio::sync::Notify::new());
        *self.test_removal_signal_pause.lock().unwrap() = Some((
            Arc::clone(&entered),
            Arc::clone(&release),
            Arc::clone(&attempted),
        ));
        (entered, release, attempted)
    }

    #[cfg(test)]
    pub(crate) fn notify_test_removal_signal_attempted(&self) {
        if let Some((_, _, attempted)) = self.test_removal_signal_pause.lock().unwrap().as_ref() {
            attempted.notify_one();
        }
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) fn notify_test_removal_signal_attempted(&self) {}

    #[cfg(test)]
    pub(crate) async fn wait_test_retirement_pause(&self) {
        let Some((entered, release)) = self.test_retirement_pause.lock().unwrap().take() else {
            return;
        };
        entered.notify_one();
        release.notified().await;
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) async fn wait_test_retirement_pause(&self) {}

    #[cfg(test)]
    async fn wait_test_retirement_removal_pause(&self) {
        let Some((entered, release)) = self.test_retirement_removal_pause.lock().unwrap().take()
        else {
            return;
        };
        entered.notify_one();
        release.notified().await;
    }

    #[cfg(not(test))]
    #[inline(always)]
    async fn wait_test_retirement_removal_pause(&self) {}

    #[cfg(test)]
    pub(crate) fn set_test_retirement_removal_pause(&self) -> PromptRegistrationPause {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self.test_retirement_removal_pause.lock().unwrap() =
            Some((Arc::clone(&entered), Arc::clone(&release)));
        (entered, release)
    }

    #[cfg(test)]
    pub(crate) fn set_test_retirement_commit_hook(&self, hook: impl FnMut(bool) + Send + 'static) {
        *self.test_retirement_commit_hook.lock().unwrap() = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn set_test_retirement_pause(&self) -> PromptRegistrationPause {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self.test_retirement_pause.lock().unwrap() =
            Some((Arc::clone(&entered), Arc::clone(&release)));
        (entered, release)
    }

    #[cfg(test)]
    pub(crate) async fn wait_test_control_pause(&self) {
        let Some((entered, release)) = self.test_control_pause.lock().unwrap().take() else {
            return;
        };
        entered.notify_one();
        release.notified().await;
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) async fn wait_test_control_pause(&self) {}

    #[cfg(test)]
    pub(crate) fn set_test_control_pause(&self) -> PromptRegistrationPause {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self.test_control_pause.lock().unwrap() =
            Some((Arc::clone(&entered), Arc::clone(&release)));
        (entered, release)
    }

    pub fn remove_cancel_token(&self, id: &str, generation: u64) {
        let removed = {
            let mut tokens = self.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner());
            match tokens.get(id) {
                Some((g, _, _)) if *g == generation => {
                    tokens.remove(id);
                    true
                }
                _ => false,
            }
        };
        if !removed {
            return;
        }
        {
            let mut steering = self.steering.lock().unwrap_or_else(|e| e.into_inner());
            if steering.get(id).is_some_and(|(g, _)| *g == generation) {
                steering.remove(id);
            }
        }
        self.cancel_causes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        self.cancel_tokens_changed.notify_waiters();
    }

    /// Cancel every active turn and wait until each owner has removed its
    /// registration. Earlier cancellation causes remain authoritative.
    pub async fn cancel_all_inflight_and_wait(&self, cause: CancelCause) {
        loop {
            let notified = self.cancel_tokens_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let tokens = {
                let token_guard = self.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner());
                if token_guard.is_empty() {
                    return;
                }
                let mut causes = self.cancel_causes.lock().unwrap_or_else(|e| e.into_inner());
                let tokens: Vec<(String, tokio_util::sync::CancellationToken)> = token_guard
                    .iter()
                    .map(|(id, (_, _, token))| (id.clone(), token.clone()))
                    .collect();
                for (id, _) in &tokens {
                    causes.entry(id.clone()).or_insert(cause);
                }
                tokens
            };
            for (_, token) in tokens {
                token.cancel();
            }
            notified.await;
        }
    }

    pub fn cancel_session(&self, id: &str) -> bool {
        self.signal_cancellation(id, CancelCause::ClientRpc)
    }

    /// Interrupt the session's running turn on an operator's behalf. Unlike
    /// [`Self::cancel_session`] it is not tied to the owning client.
    pub fn abort_session(&self, id: &str) -> bool {
        self.signal_cancellation(id, CancelCause::OperatorAbort)
    }

    /// Signal only the session incarnation observed by the caller.
    ///
    /// Holding the session map lock across the generation check and token
    /// signal prevents a same-ID replacement from receiving a stale request's
    /// cancellation.
    pub async fn signal_cancellation_for_incarnation(
        &self,
        id: &str,
        expected_generation: Option<u64>,
        cause: CancelCause,
    ) -> Option<bool> {
        let sessions = self.sessions.lock().await;
        let current_generation = sessions.get(id).map(|session| session.generation);
        if current_generation != expected_generation {
            return None;
        }
        Some(
            if cause == CancelCause::ClientRpc && expected_generation.is_none() {
                self.signal_cancellation(id, cause)
            } else {
                self.signal_cancellation_for_generation(id, expected_generation, cause)
            },
        )
    }

    /// Signal an in-flight turn before a close/delete handler waits for the
    /// session admission permit. The handler removes the session only after
    /// the admitted prompt has finalized under its original incarnation.
    pub fn signal_session_removal(&self, id: &str) -> bool {
        self.signal_cancellation(id, CancelCause::SessionRemoved)
    }

    /// Signal removal only when the in-flight turn belongs to the captured
    /// live session incarnation. A stale close must not cancel a same-ID
    /// successor that registered its prompt before the close acquired admission.
    pub fn signal_session_removal_for_generation(
        &self,
        id: &str,
        session_generation: Option<u64>,
    ) -> bool {
        self.signal_cancellation_for_generation(id, session_generation, CancelCause::SessionRemoved)
    }

    /// Signal an administrative kill only when the in-flight turn belongs to
    /// the captured live session incarnation.
    pub fn signal_session_kill_for_generation(
        &self,
        id: &str,
        session_generation: Option<u64>,
    ) -> bool {
        self.signal_cancellation_for_generation(id, session_generation, CancelCause::AdminKill)
    }

    fn signal_cancellation_for_generation(
        &self,
        id: &str,
        session_generation: Option<u64>,
        cause: CancelCause,
    ) -> bool {
        let Some(session_generation) = session_generation else {
            return false;
        };
        let tokens = self.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner());
        tokens
            .get(id)
            .filter(|(_, registered_generation, _)| {
                *registered_generation == Some(session_generation)
            })
            .map(|(_, _, token)| {
                self.record_cancel_cause(id, cause);
                token.cancel();
                true
            })
            .unwrap_or(false)
    }

    /// Authorize cancellation after the incarnation and cancellation locks.
    pub(crate) async fn signal_cancellation_authorized<G, E>(
        &self,
        id: &str,
        generation: Option<u64>,
        expected_access: Option<(u64, Option<&str>)>,
        cause: CancelCause,
        authorize: impl FnOnce(Option<&str>) -> Result<G, E>,
    ) -> Result<Option<bool>, E> {
        let sessions = self.sessions.lock().await;
        let current = sessions.get(id);
        if current.map(|session| session.generation) != generation
            || expected_access.is_some_and(|(expected_generation, owner)| {
                !current.is_some_and(|session| {
                    session.generation == expected_generation && session.owner_tui_id() == owner
                })
            })
        {
            return Ok(None);
        }
        let Some(session) = current else {
            return Ok(Some(false));
        };
        let tokens = self.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner());
        let mut causes = self.cancel_causes.lock().unwrap_or_else(|e| e.into_inner());
        let _authority = authorize(session.owner_principal_id.as_deref())?;
        let Some((_, _, token)) = tokens.get(id).filter(|(_, bound, _)| *bound == generation)
        else {
            return Ok(Some(false));
        };
        causes.insert(id.to_string(), cause);
        token.cancel();
        Ok(Some(true))
    }

    /// Signal an in-flight turn before an administrative kill waits for the
    /// session admission permit.
    pub fn signal_session_kill(&self, id: &str) -> bool {
        self.signal_cancellation(id, CancelCause::AdminKill)
    }

    fn signal_cancellation(&self, id: &str, cause: CancelCause) -> bool {
        let tokens = self.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner());
        tokens
            .get(id)
            .map(|(_, _, token)| {
                self.record_cancel_cause(id, cause);
                token.cancel();
                true
            })
            .unwrap_or(false)
    }

    /// Signal an administrative kill only for the observed live incarnation.
    /// The returned guard releases its queued-turn Kill fence share on exit;
    /// the last guard clears the fence. An already registered turn
    /// remains interrupted because that provider cancellation is irreversible.
    #[cfg(test)]
    pub(crate) async fn signal_session_kill_at_generation(
        &self,
        id: &str,
        expected_generation: u64,
    ) -> Option<LifecycleCancellation<'_>> {
        match self
            .signal_session_lifecycle_authorized(
                id,
                expected_generation,
                None,
                CancelCause::AdminKill,
                |_| Ok::<_, std::convert::Infallible>(()),
            )
            .await
        {
            Ok(result) => result,
            Err(never) => match never {},
        }
    }

    /// Combine the incarnation-owned Kill fence with current authority at the
    /// cancellation effect. Acquire state locks before the short authority hold;
    /// no revoked caller may cancel a token or leave a queued-turn fence behind.
    pub(crate) async fn signal_session_lifecycle_authorized<G, E>(
        &self,
        id: &str,
        expected_generation: u64,
        expected_access: Option<(u64, Option<&str>)>,
        cause: CancelCause,
        authorize: impl FnOnce(Option<&str>) -> Result<G, E>,
    ) -> Result<Option<LifecycleCancellation<'_>>, E> {
        let sessions = self.sessions.lock().await;
        let Some(session) = sessions
            .get(id)
            .filter(|s| s.generation == expected_generation)
        else {
            return Ok(None);
        };
        if expected_access.is_some_and(|(generation, owner)| {
            generation != session.generation || owner != session.owner_tui_id()
        }) {
            return Ok(None);
        }
        let tokens = self.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner());
        let mut causes = self.cancel_causes.lock().unwrap_or_else(|e| e.into_inner());
        let mut fences = self
            .admin_kill_fences
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _authority = authorize(session.owner_principal_id.as_deref())?;
        let admin_kill_fence = matches!(cause, CancelCause::AdminKill);
        if admin_kill_fence {
            // Each overlapping Kill owns one share; a denied or failed handler
            // must not release another admitted handler's queued-turn fence.
            match fences.get_mut(id) {
                Some(fence) if fence.session_generation == expected_generation => {
                    fence.outstanding_guards += 1;
                }
                _ => {
                    fences.insert(
                        id.to_string(),
                        AdminKillFence {
                            session_generation: expected_generation,
                            outstanding_guards: 1,
                        },
                    );
                }
            }
        }
        if let Some((_, _, token)) = tokens
            .get(id)
            .filter(|(_, generation, _)| *generation == Some(expected_generation))
        {
            causes.insert(id.to_string(), cause);
            token.cancel();
        }
        Ok(Some(LifecycleCancellation {
            store: self,
            session_id: id.to_string(),
            session_generation: expected_generation,
            admin_kill_fence,
        }))
    }

    /// Called from a durable reservation. Never wait for a live lock here:
    /// other RPC operations can already hold it while entering storage.
    pub(crate) fn try_signal_session_deletion(
        &self,
        id: &str,
        expected_generation: u64,
        expected_access: Option<(u64, Option<&str>)>,
        expected_owner: Option<&str>,
    ) -> std::io::Result<bool> {
        let busy = || std::io::Error::from(std::io::ErrorKind::WouldBlock);
        let sessions = self.sessions.try_lock().map_err(|_| busy())?;
        let Some(session) = sessions.get(id).filter(|session| {
            session.generation == expected_generation
                && session.owner_principal_id.as_deref() == expected_owner
        }) else {
            return Ok(false);
        };
        if expected_access.is_some_and(|(generation, owner)| {
            generation != session.generation || owner != session.owner_tui_id()
        }) {
            return Ok(false);
        }
        let tokens = match self.cancel_tokens.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Err(busy()),
        };
        let mut causes = match self.cancel_causes.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Err(busy()),
        };
        if let Some((_, _, token)) = tokens
            .get(id)
            .filter(|(_, generation, _)| *generation == Some(expected_generation))
        {
            causes.insert(id.to_string(), CancelCause::SessionRemoved);
            token.cancel();
        }
        Ok(true)
    }

    /// Accept steering for the turn registered under `generation`. Removed
    /// with that generation's cancel token.
    pub(crate) fn register_steering(
        &self,
        id: &str,
        generation: u64,
        sender: tokio::sync::mpsc::Sender<crate::agent::SteeringInput>,
    ) {
        self.steering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), (generation, sender));
    }

    /// Queue a steering message for the session's running turn, but only if
    /// that turn belongs to the live session incarnation the caller was
    /// authorized against. The turn's registration (which records the
    /// incarnation it runs in) and its steering sender are read and the
    /// message is queued in one critical section, so a same-id successor that
    /// replaced the authorized incarnation never receives it.
    pub fn steer_session_for_generation(
        &self,
        id: &str,
        session_generation: Option<u64>,
        input: crate::agent::SteeringInput,
    ) -> SteerOutcome {
        let Some(session_generation) = session_generation else {
            return SteerOutcome::NoActiveTurn;
        };
        // Lock order: cancel tokens, then steering (the only nesting).
        let tokens = self.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner());
        let Some((turn_generation, _, _)) = tokens
            .get(id)
            .filter(|(_, registered, _)| *registered == Some(session_generation))
        else {
            return SteerOutcome::NoActiveTurn;
        };
        let steering = self.steering.lock().unwrap_or_else(|e| e.into_inner());
        let Some((_, sender)) = steering
            .get(id)
            .filter(|(generation, _)| generation == turn_generation)
        else {
            return SteerOutcome::NoActiveTurn;
        };
        match sender.try_send(input) {
            Ok(()) => SteerOutcome::Accepted,
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => SteerOutcome::QueueFull,
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => SteerOutcome::NoActiveTurn,
        }
    }

    /// Returns true if a cancel token is registered — i.e. a turn is in flight.
    pub fn has_inflight_turn(&self, id: &str) -> bool {
        self.cancel_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(id)
    }

    /// Generation of the runtime-owned turn currently executing for a
    /// session. This is the authoritative live-turn identity for RPC status;
    /// persisted session metadata is not updated on every RPC turn.
    pub fn inflight_turn_generation(&self, id: &str) -> Option<u64> {
        self.cancel_tokens
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(id)
            .map(|(generation, _, _)| *generation)
    }

    pub async fn kill_session(&self, id: &str) -> bool {
        if let Some((_, _, token)) = self
            .cancel_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
        {
            self.record_cancel_cause(id, CancelCause::AdminKill);
            token.cancel();
        }
        let (removed, pending) = self
            .sessions
            .lock()
            .await
            .remove(id)
            .map_or((false, None), |session| (true, session.pending_generation));
        if let Some(notify) = pending {
            notify.notify_waiters();
        }
        removed
    }

    /// [`Self::kill_session`] bound to one incarnation: kills only if the
    /// live record under `id` still carries `generation`.
    pub async fn kill_session_generation(&self, id: &str, generation: u64) -> bool {
        match self
            .kill_session_generation_authorized(id, generation, |_| {
                Ok::<_, std::convert::Infallible>(())
            })
            .await
        {
            Ok(result) => result,
            Err(never) => match never {},
        }
    }

    pub(crate) async fn kill_session_generation_authorized<G, E>(
        &self,
        id: &str,
        generation: u64,
        authorize: impl FnOnce(Option<&str>) -> Result<G, E>,
    ) -> Result<bool, E> {
        let mut sessions = self.sessions.lock().await;
        let Some(session) = sessions.get(id).filter(|s| s.generation == generation) else {
            return Ok(false);
        };
        let mut tokens = self.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner());
        let mut causes = self.cancel_causes.lock().unwrap_or_else(|e| e.into_inner());
        let _authority = authorize(session.owner_principal_id.as_deref())?;
        if tokens
            .get(id)
            .is_some_and(|(_, bound, _)| *bound == Some(generation))
            && let Some((_, _, token)) = tokens.remove(id)
        {
            causes.insert(id.to_string(), CancelCause::AdminKill);
            token.cancel();
        }
        let pending = sessions
            .remove(id)
            .and_then(|session| session.pending_generation);
        if let Some(notify) = pending {
            notify.notify_waiters();
        }
        Ok(true)
    }

    /// Record the cause for an imminent cancel-token fire. Call immediately
    /// before firing so the verdict site can attribute the cancel.
    pub fn record_cancel_cause(&self, id: &str, cause: CancelCause) {
        self.cancel_causes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), cause);
    }

    /// Record a fallback cause without overwriting a more specific cancel
    /// that won the race (for example an explicit client cancel immediately
    /// before the transport disconnects).
    pub fn record_cancel_cause_if_absent(&self, id: &str, cause: CancelCause) {
        self.cancel_causes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id.to_string())
            .or_insert(cause);
    }

    /// Drain the recorded cancel cause for a session. Returns `None` only
    /// when no cancel actually fired (clean completion); every firing path
    /// records before `token.cancel()`, so `Some(_)` after a fired token is
    /// the invariant the verdict audit relies on.
    pub fn take_cancel_cause(&self, id: &str) -> Option<CancelCause> {
        self.cancel_causes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
    }

    pub async fn count(&self) -> usize {
        self.sessions.lock().await.len()
    }

    /// Count active sessions grouped by agent alias.
    pub async fn count_by_agent(&self) -> HashMap<String, usize> {
        let sessions = self.sessions.lock().await;
        let mut counts: HashMap<String, usize> = HashMap::new();
        for session in sessions.values() {
            *counts.entry(session.agent_alias.clone()).or_insert(0) += 1;
        }
        counts
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn transport_binding_revokes_on_transfer_and_drop_without_aba_revival() {
        let mut binding = super::SessionOwnerBinding::default();
        binding.rebind(Some("alice-tui".into()));
        let original = binding.revoked.clone();
        binding.rebind(Some("alice-tui".into()));
        assert!(
            !original.is_cancelled(),
            "same-TUI reconnect preserves queued steering"
        );
        binding.rebind(Some("other-tui".into()));
        assert!(original.is_cancelled());
        binding.rebind(Some("alice-tui".into()));
        assert!(
            original.is_cancelled(),
            "returning to the owner cannot revive old input"
        );
        let current = binding.revoked.clone();
        assert!(!current.is_cancelled());
        drop(binding);
        assert!(
            current.is_cancelled(),
            "session removal/replacement revokes its binding"
        );
    }

    use super::*;

    fn make_store(max: usize) -> SessionStore {
        SessionStore::new(max, Arc::new(SessionActorQueue::new(4, 10, 60)))
    }

    #[tokio::test]
    async fn operator_abort_authorizes_after_the_real_cancellation_lock() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for revoke in [true, false] {
            let store = Arc::new(make_store(4));
            store
                .insert(
                    "s".into(),
                    RpcSession::new(
                        make_agent(),
                        "test",
                        "/tmp",
                        super::super::types::ChatMode::Chat,
                    ),
                )
                .await
                .unwrap();
            let generation = store.get_generation("s").await.unwrap();
            let token = tokio_util::sync::CancellationToken::new();
            store.register_cancel_token_for_generation_for_test("s", generation, token.clone());
            let allowed = Arc::new(AtomicBool::new(true));
            let held = store.cancel_tokens.lock().unwrap();
            let waiting_store = Arc::clone(&store);
            let waiting_allowed = Arc::clone(&allowed);
            let waiter = std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap()
                    .block_on(waiting_store.signal_cancellation_authorized(
                        "s",
                        Some(generation),
                        None,
                        CancelCause::OperatorAbort,
                        |_| {
                            if waiting_allowed.load(Ordering::SeqCst) {
                                Ok(())
                            } else {
                                Err("revoked")
                            }
                        },
                    ))
            });
            // The waiter holds the map before trying cancel_tokens. Observing
            // that lock proves it reached the actual cancellation boundary.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while store.sessions.try_lock().is_ok() && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
            let reached = store.sessions.try_lock().is_err();
            if revoke {
                allowed.store(false, Ordering::SeqCst);
            }
            assert!(!token.is_cancelled());
            drop(held);
            let result = waiter.join().unwrap();
            assert!(
                reached,
                "waiter acquired the incarnation lock before revocation"
            );
            if revoke {
                assert_eq!(result, Err("revoked"));
                assert!(!token.is_cancelled());
                assert_eq!(store.take_cancel_cause("s"), None);
            } else {
                assert_eq!(result, Ok(Some(true)));
                assert!(token.is_cancelled());
                assert_eq!(
                    store.take_cancel_cause("s"),
                    Some(CancelCause::OperatorAbort)
                );
            }
        }
    }

    #[tokio::test]
    async fn history_wait_releases_map_and_refuses_replaced_incarnation() {
        let store = make_store(4);
        store
            .insert(
                "s".into(),
                RpcSession::new(
                    make_agent(),
                    "test",
                    "/tmp",
                    super::super::types::ChatMode::Chat,
                ),
            )
            .await
            .unwrap();
        let agent = store.get_agent("s").await.unwrap();
        let guard = agent.lock().await;
        let mut read = Box::pin(store.history_len("s"));
        std::future::poll_fn(|cx| {
            assert!(read.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(
            store.sessions.try_lock().is_ok(),
            "a blocked history reader must not hold the map required by Agent owners"
        );
        store.remove("s").await;
        store
            .insert(
                "s".into(),
                RpcSession::new(
                    make_agent(),
                    "test",
                    "/tmp",
                    super::super::types::ChatMode::Chat,
                ),
            )
            .await
            .unwrap();
        drop(guard);
        assert_eq!(
            read.await,
            None,
            "a queued reader must not disclose its detached predecessor or read the successor"
        );
        assert_eq!(store.history_len("s").await, Some(0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prompt_admission_registers_before_concurrent_cancellation() {
        const DEADLOCK_BOUND: std::time::Duration = std::time::Duration::from_secs(30);
        for cause in [
            CancelCause::ClientRpc,
            CancelCause::SessionRemoved,
            CancelCause::AdminKill,
            CancelCause::OperatorAbort,
        ] {
            let store = Arc::new(make_store(4));
            let entered = Arc::new(tokio::sync::Notify::new());
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let release_rx = std::sync::Mutex::new(release_rx);
            let weak_store = Arc::downgrade(&store);
            let hook_entered = Arc::clone(&entered);
            *store.test_prompt_admission_hook.lock().unwrap() = Some(Arc::new(move || {
                // This is the formerly unprotected interval: the queue has
                // granted admission but the token has not been inserted yet.
                let store = weak_store.upgrade().unwrap();
                assert!(matches!(
                    store.cancel_tokens.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                hook_entered.notify_one();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(DEADLOCK_BOUND)
                    .unwrap();
            }));
            let token = tokio_util::sync::CancellationToken::new();
            let prompt_store = Arc::clone(&store);
            let prompt_token = token.clone();
            let prompt = zeroclaw_spawn::spawn!(async move {
                let (_admission, registration) = prompt_store
                    .acquire_prompt("s", None, prompt_token.clone())
                    .await
                    .unwrap();
                prompt_token.cancelled().await;
                registration.finish()
            });
            tokio::time::timeout(DEADLOCK_BOUND, entered.notified())
                .await
                .unwrap();
            let signal_started = Arc::new(tokio::sync::Notify::new());
            let signal_entered = Arc::clone(&signal_started);
            let signal_store = Arc::clone(&store);
            let signal = tokio::task::spawn_blocking(move || {
                signal_entered.notify_one();
                match cause {
                    CancelCause::ClientRpc => signal_store.cancel_session("s"),
                    CancelCause::SessionRemoved => signal_store.signal_session_removal("s"),
                    CancelCause::AdminKill => signal_store.signal_session_kill("s"),
                    CancelCause::OperatorAbort => signal_store.abort_session("s"),
                    CancelCause::ConnectionClosed | CancelCause::ChannelGeneration => {
                        unreachable!("this test only exercises session-scoped RPC signals")
                    }
                }
            });
            tokio::time::timeout(DEADLOCK_BOUND, signal_started.notified())
                .await
                .unwrap();
            release_tx.send(()).unwrap();
            assert!(
                tokio::time::timeout(DEADLOCK_BOUND, signal)
                    .await
                    .unwrap()
                    .unwrap()
            );
            assert_eq!(
                tokio::time::timeout(DEADLOCK_BOUND, prompt)
                    .await
                    .unwrap()
                    .unwrap(),
                Some(cause)
            );
            assert!(token.is_cancelled());
            assert!(!store.has_inflight_turn("s"));
            assert_eq!(store.take_cancel_cause("s"), None);
        }
    }

    #[tokio::test]
    async fn prompt_admission_keeps_waiters_out_of_active_cancellation() {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let store = make_store(4);
        let active = tokio_util::sync::CancellationToken::new();
        let (guard, registration) = store
            .acquire_prompt("s", None, active.clone())
            .await
            .unwrap();
        let next = tokio_util::sync::CancellationToken::new();
        let mut waiter = std::pin::pin!(store.acquire_prompt("s", None, next.clone()));
        assert!(poll_fn(|cx| Poll::Ready(waiter.as_mut().poll(cx).is_pending())).await);
        assert!(store.cancel_session("s"));
        assert!(active.is_cancelled());
        assert!(!next.is_cancelled());
        assert_eq!(registration.finish(), Some(CancelCause::ClientRpc));
        drop(guard);
        let (_guard, registration) = waiter.await.unwrap();
        assert!(
            !next.is_cancelled(),
            "a queued generation must not inherit cancellation"
        );
        assert_eq!(registration.finish(), None);
    }

    #[tokio::test]
    async fn stale_generation_scoped_removal_does_not_cancel_successor_prompt() {
        let store = make_store(4);
        store
            .insert(
                "s".to_string(),
                RpcSession::new(
                    make_agent(),
                    "agent",
                    "/tmp",
                    crate::rpc::types::ChatMode::Chat,
                ),
            )
            .await
            .unwrap();
        let stale_generation = store.get_generation("s").await.unwrap();
        assert!(store.remove("s").await);
        store
            .insert(
                "s".to_string(),
                RpcSession::new(
                    make_agent(),
                    "agent",
                    "/tmp",
                    crate::rpc::types::ChatMode::Chat,
                ),
            )
            .await
            .unwrap();
        let successor_generation = store.get_generation("s").await.unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        let (_guard, registration) = store
            .acquire_prompt("s", Some(successor_generation), token.clone())
            .await
            .unwrap();

        assert!(!store.remove_generation("s", stale_generation).await);
        assert!(!store.kill_session_generation("s", stale_generation).await);
        assert_eq!(store.get_generation("s").await, Some(successor_generation));
        assert!(!store.signal_session_removal_for_generation("s", Some(stale_generation)));
        assert!(
            !token.is_cancelled(),
            "a stale close must not cancel the same-ID successor's prompt"
        );
        assert!(store.signal_session_removal_for_generation("s", Some(successor_generation)));
        assert!(token.is_cancelled());
        assert_eq!(registration.finish(), Some(CancelCause::SessionRemoved));
    }

    #[tokio::test]
    async fn generation_scoped_kill_preserves_admin_cancellation_cause() {
        let store = make_store(4);
        store
            .insert(
                "s".to_string(),
                RpcSession::new(
                    make_agent(),
                    "agent",
                    "/tmp",
                    crate::rpc::types::ChatMode::Chat,
                ),
            )
            .await
            .unwrap();
        let generation = store.get_generation("s").await.unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        let (_guard, registration) = store
            .acquire_prompt("s", Some(generation), token.clone())
            .await
            .unwrap();

        assert!(store.signal_session_kill_for_generation("s", Some(generation)));
        assert!(token.is_cancelled());
        assert_eq!(registration.finish(), Some(CancelCause::AdminKill));
    }

    #[tokio::test]
    async fn rtg_10197_generation_scoped_signals_ignore_unbound_rehydration_prompt() {
        for signal in [CancelCause::SessionRemoved, CancelCause::AdminKill] {
            let store = make_store(4);
            let token = tokio_util::sync::CancellationToken::new();
            let (_guard, registration) = store
                .acquire_prompt("reaped", None, token.clone())
                .await
                .unwrap();

            let signalled = match signal {
                CancelCause::AdminKill => store.signal_session_kill_for_generation("reaped", None),
                CancelCause::SessionRemoved => {
                    store.signal_session_removal_for_generation("reaped", None)
                }
                _ => unreachable!(),
            };

            assert!(
                !signalled,
                "a generation-scoped {signal:?} must not match an unbound prompt"
            );
            assert!(
                !token.is_cancelled(),
                "close, kill, or delete must wait for the rehydrating prompt to publish its generation"
            );
            assert_eq!(registration.finish(), None);
        }
    }

    #[tokio::test]
    async fn client_cancellation_signals_unbound_prompt_registration() {
        let store = make_store(4);
        let token = tokio_util::sync::CancellationToken::new();
        let (_guard, registration) = store
            .acquire_prompt("reaped", None, token.clone())
            .await
            .unwrap();

        assert_eq!(
            store
                .signal_cancellation_for_incarnation("reaped", None, CancelCause::ClientRpc)
                .await,
            Some(true)
        );
        assert!(token.is_cancelled());
        assert_eq!(registration.finish(), Some(CancelCause::ClientRpc));
    }

    #[tokio::test]
    async fn prompt_admission_dropped_waiter_leaves_no_registration() {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        let store = make_store(4);
        let guard = store.session_queue.acquire("s").await.unwrap();
        {
            let mut waiter = std::pin::pin!(store.acquire_prompt(
                "s",
                None,
                tokio_util::sync::CancellationToken::new()
            ));
            assert!(poll_fn(|cx| Poll::Ready(waiter.as_mut().poll(cx).is_pending())).await);
            assert!(!store.has_inflight_turn("s"));
            assert!(!store.cancel_session("s"));
        }
        assert_eq!(store.session_queue.queue_depth("s").await, 1);
        drop(guard);
        let token = tokio_util::sync::CancellationToken::new();
        let (_guard, registration) = store
            .acquire_prompt("s", None, token.clone())
            .await
            .unwrap();
        assert!(!token.is_cancelled());
        drop(registration);
        assert!(!store.has_inflight_turn("s"));
    }

    fn make_agent() -> Agent {
        use crate::agent::dispatcher::NativeToolDispatcher;
        use crate::observability::NoopObserver;

        let mem_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem = Arc::from(
            zeroclaw_memory::create_memory(&mem_cfg, &std::env::temp_dir(), None).unwrap(),
        );

        Agent::builder()
            .model_provider(Box::new(StubProvider))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(mem)
            .observer(Arc::new(NoopObserver {}) as Arc<dyn crate::observability::Observer>)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::env::temp_dir())
            .build()
            .unwrap()
    }

    /// Minimal provider that satisfies the builder. Never called in these tests.
    struct StubProvider;

    #[async_trait::async_trait]
    impl zeroclaw_providers::ModelProvider for StubProvider {
        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok(String::new())
        }
        async fn chat(
            &self,
            _: zeroclaw_providers::ChatRequest<'_>,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<zeroclaw_providers::ChatResponse> {
            Ok(zeroclaw_providers::ChatResponse {
                text: Some("stub".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            })
        }
    }
    impl zeroclaw_api::attribution::Attributable for StubProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "stub"
        }
    }

    #[tokio::test]
    async fn insert_and_count() {
        let store = make_store(4);
        assert_eq!(store.count().await, 0);

        store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        assert_eq!(store.count().await, 1);
    }

    #[tokio::test]
    async fn session_mode_replacement_rejects_owner_change_without_generation_change() {
        let store = make_store(1);
        let mode = crate::rpc::types::ChatMode::Chat;
        let candidate = || RpcSession::new(make_agent(), "a", ".", mode.clone());
        store
            .insert_if_absent("s".into(), candidate().with_owner(Some("first".into())))
            .await
            .unwrap();
        let original = store.get_agent("s").await.unwrap();
        let generation = store.get_generation("s").await.unwrap();
        store
            .resume_existing("s", "a", &mode, Some("second".into()), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(store.get_generation("s").await, Some(generation));
        assert_eq!(
            store
                .publish_prepared_with_access(
                    "s".into(),
                    candidate(),
                    Some(generation),
                    Some((generation, Some("first"))),
                )
                .await,
            Err("session changed during preparation"),
        );
        assert!(Arc::ptr_eq(&original, &store.get_agent("s").await.unwrap()));
        assert_eq!(store.get_generation("s").await, Some(generation));
        store
            .publish_prepared_with_access(
                "s".into(),
                candidate().with_owner(Some("second".into())),
                Some(generation),
                Some((generation, Some("second"))),
            )
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(
            &original,
            &store.get_agent("s").await.unwrap()
        ));
    }

    #[tokio::test]
    async fn deletion_try_effect_preserves_session_when_cause_lock_is_held() {
        let store = make_store(1);
        store
            .insert_if_absent(
                "s".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let agent = store.get_agent("s").await.unwrap();
        let generation = store.get_generation("s").await.unwrap();
        {
            let _causes = store.cancel_causes.lock().unwrap();
            assert_eq!(
                store
                    .try_signal_session_deletion("s", generation, None, None)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::WouldBlock
            );
            assert_eq!(
                store
                    .try_remove_generation_bound("s", generation, &agent, None)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
        assert_eq!(store.get_generation("s").await, Some(generation));
        assert!(
            store
                .try_remove_generation_bound("s", generation, &agent, None)
                .unwrap()
        );
        assert!(store.get_generation("s").await.is_none());
    }

    #[tokio::test]
    async fn session_mode_replacement_publication_is_capacity_neutral_and_fenced() {
        let store = make_store(1);
        let candidate =
            || RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat);
        store
            .insert_if_absent("s".into(), candidate())
            .await
            .unwrap();
        let first = store.get_agent("s").await.unwrap();
        let first_generation = store.get_generation("s").await.unwrap();
        store
            .publish_prepared("s".into(), candidate(), Some(first_generation))
            .await
            .unwrap();
        let successor = store.get_agent("s").await.unwrap();
        let successor_generation = store.get_generation("s").await.unwrap();
        assert!(!Arc::ptr_eq(&first, &successor));
        assert_eq!(successor_generation, first_generation + 1);
        assert_eq!(store.count().await, 1);
        assert_eq!(
            store.insert_if_absent("other".into(), candidate()).await,
            Err("session limit reached")
        );

        // A stale candidate must neither replace the successor nor advance its generation.
        assert_eq!(
            store
                .publish_prepared("s".into(), candidate(), Some(first_generation))
                .await,
            Err("session changed during preparation")
        );
        assert!(Arc::ptr_eq(
            &successor,
            &store.get_agent("s").await.unwrap()
        ));
        assert_eq!(store.get_generation("s").await, Some(successor_generation));
        assert_eq!(
            store.insert_if_absent("s".into(), candidate()).await,
            Err("session already exists")
        );

        store.remove("s").await;
        assert_eq!(
            store
                .publish_prepared("s".into(), candidate(), Some(successor_generation))
                .await,
            Err("session changed during preparation")
        );
        assert_eq!(
            store.count().await,
            0,
            "removed session must not be resurrected"
        );
    }

    #[tokio::test]
    async fn remove_generation_only_kills_matching_session() {
        // A re-insert under the same id bumps the generation, so cleanup
        // must use the generation captured at insert time to spare a
        // concurrent successor.
        let store = make_store(4);
        let g1 = store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        // Concurrent caller replaces the entry with a successor.
        let g2 = store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "b", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        assert!(g2 > g1, "second insert must have a higher generation");
        // The original caller's cleanup uses the stale generation
        // and must be a no-op.
        let removed = store.remove_generation("s1", g1).await;
        assert!(!removed, "stale generation must NOT remove the successor");
        // The successor is still in the store.
        assert!(store.get_agent("s1").await.is_some());
        // The original caller can't free the slot either; only
        // a matching generation succeeds.
        let removed = store.remove_generation("s1", g2).await;
        assert!(removed, "matching generation must remove the entry");
        assert!(store.get_agent("s1").await.is_none());
    }

    #[tokio::test]
    async fn remove_generation_is_noop_when_session_absent() {
        let store = make_store(4);
        let removed = store.remove_generation("never_inserted", 1).await;
        assert!(!removed);
    }

    #[tokio::test]
    async fn remove_generation_skips_unrelated_session() {
        // Removing a session with a stale generation must not
        // affect an unrelated session under a different id.
        let store = make_store(4);
        store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        // Pass s1's id but a generation no session ever had.
        let removed = store.remove_generation("s1", 999).await;
        assert!(!removed);
        assert!(store.get_agent("s1").await.is_some());
    }

    /// Concurrent-replacement race: a second caller installs a replacement
    /// session under the same id while the original caller's lazy-install
    /// fails and runs cleanup. The stale-generation cleanup must neither
    /// remove the successor nor clear (cancel) the successor's in-flight turn
    /// token.
    #[tokio::test]
    async fn remove_generation_stale_does_not_cancel_live_replacements_turn() {
        use tokio_util::sync::CancellationToken;

        let store = make_store(4);
        let g1 = store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        // The live session has a turn in flight.
        let live = CancellationToken::new();
        let live_cancel_gen = store.register_cancel_token("s1", live.clone());
        assert!(store.has_inflight_turn("s1"));

        // A concurrent caller replaces the entry with a successor.
        let g2 = store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "b", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        assert!(g2 > g1, "replacement must have a higher generation");

        // The original caller's cleanup uses the stale generation; it must be
        // a no-op that keeps the successor AND its in-flight turn alive.
        let removed = store.remove_generation("s1", g1).await;
        assert!(
            !removed,
            "stale-generation cleanup must not remove the successor"
        );
        assert!(
            store.has_inflight_turn("s1"),
            "stale-generation cleanup must not clear the replacement's turn token"
        );
        assert!(
            !live.is_cancelled(),
            "the replacement's in-flight turn token must not be cancelled"
        );

        // Clean up the successor and its turn.
        store.remove_cancel_token("s1", live_cancel_gen);
        let removed = store.remove_generation("s1", g2).await;
        assert!(removed);
        assert!(!store.has_inflight_turn("s1"));
    }

    #[tokio::test]
    async fn set_and_get_plan_round_trips() {
        use zeroclaw_api::plan::{PlanEntry, PlanPriority, PlanStatus};
        fn sample_entry(content: &str, status: PlanStatus) -> PlanEntry {
            PlanEntry {
                content: content.to_string(),
                status,
                priority: PlanPriority::Medium,
                active_form: None,
            }
        }

        let store = make_store(4);
        store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();

        // Fresh session has an empty (but present) plan.
        assert!(store.get_plan("s1").await.unwrap().is_empty());

        let plan = vec![
            sample_entry("A", PlanStatus::Completed),
            sample_entry("B", PlanStatus::InProgress),
        ];
        store.set_plan("s1", plan.clone()).await;
        assert_eq!(store.get_plan("s1").await.unwrap(), plan);

        // Whole-list replace: empty list clears.
        store.set_plan("s1", vec![]).await;
        assert!(store.get_plan("s1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn get_plan_none_for_unknown_session() {
        let store = make_store(4);
        assert!(store.get_plan("does-not-exist").await.is_none());
    }

    #[tokio::test]
    async fn plan_persistence_failure_is_generation_fenced_and_dropped_on_retire() {
        use zeroclaw_rpc_proto::types::PlanPersistenceOperation;

        let store = make_store(4);
        let gen1 = store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Acp),
            )
            .await
            .unwrap();

        assert_eq!(store.get_plan_persistence_failure("s1", gen1).await, None);
        assert!(
            store
                .set_plan_persistence_failure("s1", gen1, PlanPersistenceOperation::Load)
                .await
        );
        assert_eq!(
            store.get_plan_persistence_failure("s1", gen1).await,
            Some(PlanPersistenceOperation::Load)
        );

        // Transitioning Load -> Write notifies; repeated Write deduplicates.
        assert!(
            store
                .set_plan_persistence_failure("s1", gen1, PlanPersistenceOperation::Write)
                .await
        );
        assert!(
            !store
                .set_plan_persistence_failure("s1", gen1, PlanPersistenceOperation::Write)
                .await
        );

        // Mismatched generations cannot read, overwrite, or clear the live entry.
        assert_eq!(
            store.get_plan_persistence_failure("s1", gen1 + 1).await,
            None
        );
        assert!(
            !store
                .set_plan_persistence_failure("s1", gen1 + 1, PlanPersistenceOperation::Load)
                .await
        );
        assert!(!store.clear_plan_persistence_failure("s1", gen1 + 1).await);
        assert_eq!(
            store.get_plan_persistence_failure("s1", gen1).await,
            Some(PlanPersistenceOperation::Write)
        );

        // Matching clear resets the status and re-arms future notices.
        assert!(store.clear_plan_persistence_failure("s1", gen1).await);
        assert!(!store.clear_plan_persistence_failure("s1", gen1).await);
        assert_eq!(store.get_plan_persistence_failure("s1", gen1).await, None);

        // Removing the session retires its failure state with the live entry.
        assert!(
            store
                .set_plan_persistence_failure("s1", gen1, PlanPersistenceOperation::Write)
                .await
        );
        assert!(store.remove("s1").await);
        assert_eq!(store.get_plan_persistence_failure("s1", gen1).await, None);

        let gen2 = store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Acp),
            )
            .await
            .unwrap();
        assert!(gen2 > gen1);
        assert_eq!(store.get_plan_persistence_failure("s1", gen2).await, None);
        assert!(
            !store
                .set_plan_persistence_failure("s1", gen1, PlanPersistenceOperation::Write)
                .await
        );
        assert_eq!(store.get_plan_persistence_failure("s1", gen2).await, None);
    }

    #[tokio::test]
    async fn insert_rejects_over_limit() {
        let store = make_store(1);
        store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let err = store
            .insert(
                "s2".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn get_agent_returns_arc() {
        let store = make_store(4);
        store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        assert!(store.get_agent("s1").await.is_some());
        assert!(store.get_agent("nonexistent").await.is_none());
    }

    #[tokio::test]
    async fn set_overrides_applies_model_and_temperature_live() {
        let store = make_store(4);
        store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();

        let merged = store
            .set_overrides(
                "s1",
                SessionOverrides {
                    model: Some("model-x".into()),
                    temperature: Some(0.42),
                    ..Default::default()
                },
            )
            .await
            .expect("session exists");
        assert_eq!(merged.model.as_deref(), Some("model-x"));
        assert_eq!(merged.temperature, Some(0.42));

        // The override is applied to the live agent immediately.
        let agent = store.get_agent("s1").await.unwrap();
        let (_, _, model_name) = agent.lock().await.attribution_fields();
        assert_eq!(model_name, "model-x");
    }

    #[tokio::test]
    async fn set_overrides_records_model_provider_without_rebuilding() {
        // The store records the model_provider override but does NOT rebuild the
        // provider box — that is the dispatcher's job (needs Config). Here we
        // only assert the field round-trips through the merge.
        let store = make_store(4);
        store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();

        let merged = store
            .set_overrides(
                "s1",
                SessionOverrides {
                    model_provider: Some("anthropic.default".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("session exists");
        assert_eq!(merged.model_provider.as_deref(), Some("anthropic.default"));
    }

    #[tokio::test]
    async fn provider_switch_without_model_clears_prior_model() {
        // Switching provider with no explicit model must drop the prior
        // model override so the dispatcher resolves the new alias's
        // configured model (e.g. Ollama alias must not keep a Claude model).
        let store = make_store(4);
        store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        store
            .set_overrides(
                "s1",
                SessionOverrides {
                    model: Some("claude-opus-4-5".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("session exists");
        let merged = store
            .set_overrides(
                "s1",
                SessionOverrides {
                    model_provider: Some("ollama.default".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("session exists");
        assert_eq!(merged.model_provider.as_deref(), Some("ollama.default"));
        assert_eq!(
            merged.model, None,
            "a provider-only switch must clear the lingering model override"
        );
    }

    #[tokio::test]
    async fn set_overrides_missing_session_is_none() {
        let store = make_store(4);
        assert!(
            store
                .set_overrides("ghost", SessionOverrides::default())
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn remove_cleans_up() {
        let store = make_store(4);
        store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();

        let token = tokio_util::sync::CancellationToken::new();
        store.register_cancel_token("s1", token.clone());

        assert!(store.remove("s1").await);
        assert_eq!(store.count().await, 0);
        // Cancel token was also removed -- cancelling is a no-op now.
        assert!(!store.cancel_session("s1"));
    }

    #[tokio::test]
    async fn remove_nonexistent_returns_false() {
        let store = make_store(4);
        assert!(!store.remove("ghost").await);
    }

    #[tokio::test]
    async fn evict_same_mode_sibling_drops_only_same_mode_owner() {
        use crate::rpc::types::ChatMode;
        let store = make_store(8);
        let mk = |mode: ChatMode, owner: &str| {
            RpcSession::new(make_agent(), "a", ".", mode).with_owner(Some(owner.to_string()))
        };
        store
            .insert("old_chat".into(), mk(ChatMode::Chat, "tui1"))
            .await
            .unwrap();
        store
            .insert("old_code".into(), mk(ChatMode::Acp, "tui1"))
            .await
            .unwrap();
        store
            .insert("other_chat".into(), mk(ChatMode::Chat, "tui2"))
            .await
            .unwrap();
        store
            .insert("new_chat".into(), mk(ChatMode::Chat, "tui1"))
            .await
            .unwrap();

        let evicted = store
            .evict_same_mode_sibling("tui1", &ChatMode::Chat, "new_chat")
            .await;

        let ids: Vec<&str> = evicted.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["old_chat"]);
        assert!(
            store.get_agent("new_chat").await.is_some(),
            "new session preserved"
        );
        assert!(
            store.get_agent("old_code").await.is_some(),
            "cross-mode Code session preserved"
        );
        assert!(
            store.get_agent("other_chat").await.is_some(),
            "other TUI session preserved"
        );
        assert!(
            store.get_agent("old_chat").await.is_none(),
            "abandoned same-mode session evicted"
        );
    }

    #[tokio::test]
    async fn evict_same_mode_sibling_skips_in_flight_turn() {
        use crate::rpc::types::ChatMode;
        let store = make_store(8);
        let mk = |mode: ChatMode, owner: &str| {
            RpcSession::new(make_agent(), "a", ".", mode).with_owner(Some(owner.to_string()))
        };
        store
            .insert("busy_chat".into(), mk(ChatMode::Chat, "tui1"))
            .await
            .unwrap();
        store
            .insert("new_chat".into(), mk(ChatMode::Chat, "tui1"))
            .await
            .unwrap();
        // A registered cancel token marks a turn in flight: a spawned prompt
        // task still holds an Agent clone, so this session must NOT be force
        // evicted (that is the reaper's documented mid-turn freeze).
        let token = tokio_util::sync::CancellationToken::new();
        store.register_cancel_token("busy_chat", token.clone());

        let evicted = store
            .evict_same_mode_sibling("tui1", &ChatMode::Chat, "new_chat")
            .await;

        assert!(
            evicted.is_empty(),
            "in-flight same-mode session must be left to finish its turn"
        );
        assert!(
            store.get_agent("busy_chat").await.is_some(),
            "mid-turn session preserved"
        );
        assert!(
            !token.is_cancelled(),
            "eviction must not fire a mid-turn cancel token"
        );
    }

    #[tokio::test]
    async fn cancel_token_lifecycle() {
        let store = make_store(4);
        let token = tokio_util::sync::CancellationToken::new();
        let generation = store.register_cancel_token("s1", token.clone());

        assert!(!token.is_cancelled());
        assert!(store.cancel_session("s1"));
        assert!(token.is_cancelled());

        // Second cancel returns false (token was consumed by remove).
        store.remove_cancel_token("s1", generation);
        assert!(!store.cancel_session("s1"));
    }

    #[tokio::test]
    async fn stale_incarnation_cannot_cancel_a_same_id_successor() {
        let store = make_store(4);
        store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let old_generation = store.get_generation("s1").await;
        store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let successor = tokio_util::sync::CancellationToken::new();
        store.register_cancel_token("s1", successor.clone());

        assert_eq!(
            store
                .signal_cancellation_for_incarnation("s1", old_generation, CancelCause::ClientRpc,)
                .await,
            None
        );
        assert!(!successor.is_cancelled());
    }

    #[tokio::test]
    async fn admin_kill_fence_survives_overlapping_full_queue_rejection() {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        for mode in [
            crate::rpc::types::ChatMode::Chat,
            crate::rpc::types::ChatMode::Acp,
        ] {
            let queue = Arc::new(SessionActorQueue::new(3, 10, 60));
            let store = SessionStore::new(4, queue.clone());
            store
                .insert("s".into(), RpcSession::new(make_agent(), "a", ".", mode))
                .await
                .unwrap();
            let generation = store.get_generation("s").await.unwrap();
            let active = queue.acquire("s").await.unwrap();
            let token = tokio_util::sync::CancellationToken::new();
            let mut prompt =
                std::pin::pin!(store.acquire_prompt("s", Some(generation), token.clone()));
            poll_fn(|cx| {
                assert!(prompt.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;

            let first = store
                .signal_session_kill_at_generation("s", generation)
                .await
                .unwrap();
            let mut waiting_kill = std::pin::pin!(queue.acquire("s"));
            poll_fn(|cx| {
                assert!(waiting_kill.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            let rejected = store
                .signal_session_kill_at_generation("s", generation)
                .await
                .unwrap();
            assert!(matches!(
                queue.acquire("s").await,
                Err(zeroclaw_infra::session_queue::SessionQueueError::QueueFull { .. })
            ));
            // The rejected handler exits while the first Kill still waits
            // behind this prompt. It must release only its own fence share.
            drop(rejected);
            drop(active);

            let (prompt_permit, registration) = prompt.as_mut().await.unwrap();
            assert!(
                token.is_cancelled(),
                "the outstanding Kill must fence the queued prompt"
            );
            assert_eq!(registration.finish(), Some(CancelCause::AdminKill));
            drop(prompt_permit);
            let kill_permit = waiting_kill.as_mut().await.unwrap();
            // Model a failed durable Kill: the surviving incarnation becomes
            // usable only after its last Kill guard exits under admission.
            drop(first);
            drop(kill_permit);
            let next = tokio_util::sync::CancellationToken::new();
            let (_permit, registration) = store
                .acquire_prompt("s", Some(generation), next.clone())
                .await
                .unwrap();
            assert!(
                !next.is_cancelled(),
                "a completed failed Kill must not poison later work"
            );
            assert_eq!(registration.finish(), None);
        }
    }

    #[tokio::test]
    async fn admin_kill_fence_stays_until_last_guard_in_either_drop_order() {
        for drop_first in [false, true] {
            let store = make_store(4);
            store
                .insert(
                    "s".into(),
                    RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
                )
                .await
                .unwrap();
            let generation = store.get_generation("s").await.unwrap();
            let first = store
                .signal_session_kill_at_generation("s", generation)
                .await
                .unwrap();
            let second = store
                .signal_session_kill_at_generation("s", generation)
                .await
                .unwrap();
            let remaining = if drop_first {
                drop(first);
                second
            } else {
                drop(second);
                first
            };
            let token = tokio_util::sync::CancellationToken::new();
            let (permit, registration) = store
                .acquire_prompt("s", Some(generation), token.clone())
                .await
                .unwrap();
            assert!(
                token.is_cancelled(),
                "either remaining guard must retain the fence"
            );
            assert_eq!(registration.finish(), Some(CancelCause::AdminKill));
            drop(permit);
            drop(remaining);
            let next = tokio_util::sync::CancellationToken::new();
            let (_permit, registration) = store
                .acquire_prompt("s", Some(generation), next.clone())
                .await
                .unwrap();
            assert!(!next.is_cancelled());
            assert_eq!(registration.finish(), None);
        }
    }

    #[tokio::test]
    async fn refused_lifecycle_authority_neither_cancels_nor_fences_a_turn() {
        let store = make_store(4);
        store
            .insert(
                "guarded".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let generation = store.get_generation("guarded").await.unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        let (permit, registration) = store
            .acquire_prompt("guarded", Some(generation), token.clone())
            .await
            .unwrap();
        let result = store
            .signal_session_lifecycle_authorized(
                "guarded",
                generation,
                None,
                CancelCause::AdminKill,
                |_| Err::<(), _>("revoked"),
            )
            .await;
        assert!(matches!(result, Err("revoked")));
        assert!(!token.is_cancelled());
        assert_eq!(registration.finish(), None);
        drop(permit);
        let next = tokio_util::sync::CancellationToken::new();
        let (_permit, registration) = store
            .acquire_prompt("guarded", Some(generation), next.clone())
            .await
            .unwrap();
        assert!(
            !next.is_cancelled(),
            "refused Kill must not poison queued work"
        );
        assert_eq!(registration.finish(), None);
    }

    #[tokio::test]
    async fn admin_kill_fence_old_guard_cannot_clear_successor() {
        let store = make_store(4);
        store
            .insert(
                "s".into(),
                RpcSession::new(make_agent(), "old", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let predecessor = store.get_generation("s").await.unwrap();
        let old = store
            .signal_session_kill_at_generation("s", predecessor)
            .await
            .unwrap();
        store
            .insert(
                "s".into(),
                RpcSession::new(
                    make_agent(),
                    "successor",
                    ".",
                    crate::rpc::types::ChatMode::Chat,
                ),
            )
            .await
            .unwrap();
        let successor = store.get_generation("s").await.unwrap();
        assert_ne!(predecessor, successor);
        let current = store
            .signal_session_kill_at_generation("s", successor)
            .await
            .unwrap();
        drop(old);
        let token = tokio_util::sync::CancellationToken::new();
        let (permit, registration) = store
            .acquire_prompt("s", Some(successor), token.clone())
            .await
            .unwrap();
        assert!(
            token.is_cancelled(),
            "the successor retains its own Kill fence"
        );
        assert_eq!(registration.finish(), Some(CancelCause::AdminKill));
        drop(permit);
        drop(current);
        let next = tokio_util::sync::CancellationToken::new();
        let (_permit, registration) = store
            .acquire_prompt("s", Some(successor), next.clone())
            .await
            .unwrap();
        assert!(!next.is_cancelled());
        assert_eq!(registration.finish(), None);
    }

    #[tokio::test]
    async fn cancel_all_inflight_waits_for_every_registration_to_leave() {
        let store = Arc::new(make_store(4));
        let first = tokio_util::sync::CancellationToken::new();
        let second = tokio_util::sync::CancellationToken::new();
        let first_generation = store.register_cancel_token("first", first.clone());
        let second_generation = store.register_cancel_token("second", second.clone());

        let waiting_store = Arc::clone(&store);
        let waiting = zeroclaw_spawn::spawn!(async move {
            waiting_store
                .cancel_all_inflight_and_wait(CancelCause::ChannelGeneration)
                .await;
        });

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            first.cancelled().await;
            second.cancelled().await;
        })
        .await
        .expect("all registered turns should be cancelled");
        assert!(!waiting.is_finished(), "drain must wait for token owners");

        store.remove_cancel_token("first", first_generation);
        assert!(
            !waiting.is_finished(),
            "one remaining owner must keep the drain open"
        );
        store.remove_cancel_token("second", second_generation);
        tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .expect("drain should complete after every owner unregisters")
            .expect("drain task should not panic");
    }

    #[tokio::test]
    async fn reregister_force_cancels_prior_turn() {
        let store = make_store(4);
        let old = tokio_util::sync::CancellationToken::new();
        let old_gen = store.register_cancel_token("s", old.clone());

        let new = tokio_util::sync::CancellationToken::new();
        let new_gen = store.register_cancel_token("s", new.clone());

        assert!(old.is_cancelled(), "re-register must kill the prior turn");
        assert!(!new.is_cancelled());
        assert_ne!(old_gen, new_gen);

        store.remove_cancel_token("s", old_gen);
        assert!(
            store.cancel_session("s"),
            "stale-generation remove must not orphan the live turn's token"
        );
        assert!(new.is_cancelled());
    }

    #[tokio::test]
    async fn stale_remove_is_a_noop() {
        let store = make_store(4);
        let token = tokio_util::sync::CancellationToken::new();
        let generation = store.register_cancel_token("s", token.clone());
        store.remove_cancel_token("s", generation.wrapping_sub(1));
        assert!(
            store.cancel_session("s"),
            "a remove with a non-matching generation must leave the token intact"
        );
    }

    #[tokio::test]
    async fn stale_lifecycle_signal_cannot_cancel_or_remove_same_id_successor() {
        use crate::rpc::types::ChatMode;

        let store = make_store(4);
        store
            .insert(
                "reused".to_string(),
                RpcSession::new(make_agent(), "a", ".", ChatMode::Chat),
            )
            .await
            .unwrap();
        let predecessor_generation = store.get_generation("reused").await.unwrap();

        store
            .insert(
                "reused".to_string(),
                RpcSession::new(make_agent(), "b", ".", ChatMode::Chat),
            )
            .await
            .unwrap();
        let successor_generation = store.get_generation("reused").await.unwrap();
        assert_ne!(predecessor_generation, successor_generation);

        let token = tokio_util::sync::CancellationToken::new();
        let (_permit, registration) = store
            .acquire_prompt("reused", Some(successor_generation), token.clone())
            .await
            .expect("the successor prompt must enter production admission");
        assert!(
            !store.signal_cancellation_for_generation(
                "reused",
                Some(predecessor_generation),
                CancelCause::SessionRemoved,
            ),
            "a stale close/delete signal must not target a successor token"
        );
        assert!(
            !token.is_cancelled(),
            "a stale close/delete signal must leave the successor turn live"
        );
        assert!(
            !store
                .remove_generation("reused", predecessor_generation)
                .await,
            "a stale close/delete must not remove the successor"
        );
        assert!(
            !store
                .kill_session_generation("reused", predecessor_generation)
                .await,
            "a stale kill must not remove the successor"
        );
        assert_eq!(
            store.get_generation("reused").await,
            Some(successor_generation),
            "the successor must remain the live incarnation"
        );
        drop(registration);
    }

    #[tokio::test]
    async fn cancel_nonexistent_returns_false() {
        let store = make_store(4);
        assert!(!store.cancel_session("nope"));
    }

    #[tokio::test]
    async fn list_ids() {
        let store = make_store(4);
        store
            .insert(
                "b".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        store
            .insert(
                "a".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let mut ids = store.list_ids().await;
        ids.sort();
        assert_eq!(ids, vec!["a", "b"]);
    }

    #[tokio::test]
    async fn touch_updates_last_active() {
        let store = make_store(4);
        store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();

        let before = { store.sessions.lock().await.get("s1").unwrap().last_active };
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        store.touch("s1").await;
        let after = { store.sessions.lock().await.get("s1").unwrap().last_active };
        assert!(after > before);
    }

    #[tokio::test]
    async fn session_persists_after_transport_disconnect() {
        let store = make_store(4);
        store
            .insert(
                "s1".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat)
                    .with_owner(Some("tui-x".to_string())),
            )
            .await
            .unwrap();
        // Simulate transport disconnect — store must still hold the session.
        assert_eq!(
            store.count().await,
            1,
            "session must survive transport disconnect"
        );
    }

    #[tokio::test]
    async fn kill_session_cancels_inflight_and_removes() {
        let store = make_store(4);
        store
            .insert(
                "live".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        store.register_cancel_token("live", token.clone());

        let removed = store.kill_session("live").await;
        assert!(removed, "kill_session must return true for a real session");
        assert!(
            token.is_cancelled(),
            "kill_session must fire the cancel token"
        );
        assert_eq!(store.count().await, 0, "session must be removed");
    }

    #[tokio::test]
    async fn kill_session_idle_session_removed() {
        let store = make_store(4);
        store
            .insert(
                "cold".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        // No cancel token registered.
        let removed = store.kill_session("cold").await;
        assert!(removed);
        assert_eq!(store.count().await, 0);
    }

    #[tokio::test]
    async fn kill_session_missing_returns_false() {
        let store = make_store(4);
        assert!(!store.kill_session("ghost").await);
    }

    #[tokio::test]
    async fn kill_session_cause_is_admin_kill() {
        let store = make_store(4);
        store
            .insert(
                "s".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        store.register_cancel_token("s", token.clone());

        store.kill_session("s").await;
        // The verdict site must see AdminKill, not None.
        assert_eq!(
            store.take_cancel_cause("s"),
            Some(CancelCause::AdminKill),
            "kill_session must preserve AdminKill cause for verdict-site attribution"
        );
    }

    // ── generation-gated stale-refresh regression tests ──

    use crate::agent::dispatcher::NativeToolDispatcher;

    #[tokio::test]
    async fn insert_stamps_monotonic_generation() {
        let store = make_store(4);
        store
            .insert(
                "a".into(),
                RpcSession::new(make_agent(), "x", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        store
            .insert(
                "b".into(),
                RpcSession::new(make_agent(), "x", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let g_a = store.get_generation("a").await.unwrap();
        let g_b = store.get_generation("b").await.unwrap();
        assert_ne!(g_a, g_b, "each insert must stamp a unique generation");

        // Replace "a" — the successor must get a new generation.
        store
            .insert(
                "a".into(),
                RpcSession::new(make_agent(), "x", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let g_a2 = store.get_generation("a").await.unwrap();
        assert_ne!(
            g_a, g_a2,
            "replacing a same-ID session must bump the generation"
        );
    }

    #[tokio::test]
    async fn configure_authorized_rejects_stale_generation() {
        let store = make_store(4);
        store
            .insert(
                "s".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let captured_gen = store.get_generation("s").await.unwrap();

        // Replace the session so generation advances.
        store
            .insert(
                "s".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();

        // Stale generation must be rejected — successor untouched.
        let result = store
            .configure_authorized(
                "s",
                captured_gen,
                SessionOverrides {
                    model: Some("intruder".into()),
                    ..Default::default()
                },
                true,
                None,
                |_| Ok::<(), ()>(()),
            )
            .await;
        assert!(
            matches!(result, Ok(None)),
            "stale generation must be rejected"
        );

        // Successor's overrides must remain default.
        let overrides = store.get_overrides("s").await.unwrap();
        assert_eq!(overrides.model, None, "successor model must be untouched");
        assert_eq!(
            overrides.temperature, None,
            "successor temperature must be untouched"
        );
    }

    #[tokio::test]
    async fn configure_authorized_accepts_current_generation() {
        let store = make_store(4);
        store
            .insert(
                "s".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let captured_gen = store.get_generation("s").await.unwrap();

        let result = store
            .configure_authorized(
                "s",
                captured_gen,
                SessionOverrides {
                    model: Some("valid".into()),
                    temperature: Some(0.7),
                    ..Default::default()
                },
                true,
                None,
                |_| Ok::<(), ()>(()),
            )
            .await;
        let overrides = result
            .expect("the commit is authorized")
            .expect("current generation must be accepted");
        assert_eq!(overrides.model.as_deref(), Some("valid"));
        assert_eq!(overrides.temperature, Some(0.7));
    }

    fn test_model_provider_update(
        provider_name: &str,
        model_name: &str,
        temperature: Option<Option<f64>>,
        multimodal_config: zeroclaw_config::schema::MultimodalConfig,
    ) -> ModelProviderUpdate {
        ModelProviderUpdate {
            model_provider: Box::new(StubProvider),
            model_provider_name: provider_name.into(),
            model_name: model_name.into(),
            model_route_resolver: Arc::new(zeroclaw_providers::router::ModelRouteResolver::new(
                Vec::new(),
                provider_name.into(),
                model_name.into(),
            )),
            tool_dispatcher: Box::new(NativeToolDispatcher),
            config_generation: Arc::new(zeroclaw_config::schema::Config::default()),
            temperature,
            multimodal_config,
        }
    }

    #[tokio::test]
    async fn apply_model_provider_rejects_stale_generation() {
        let store = make_store(4);
        store
            .insert(
                "s".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let captured_gen = store.get_generation("s").await.unwrap();

        // Replace the session so generation advances.
        store
            .insert(
                "s".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();

        let applied = store
            .apply_model_provider(
                "s",
                captured_gen,
                test_model_provider_update(
                    "stale-provider",
                    "stale-model",
                    Some(Some(0.99)),
                    zeroclaw_config::schema::MultimodalConfig::default(),
                ),
            )
            .await;
        assert!(
            !applied,
            "stale generation must be rejected by apply_model_provider"
        );

        // Successor must retain the default agent identity — the stale
        // provider refresh must not have touched it.
        let agent = store.get_agent("s").await.unwrap();
        let (_, provider_name, model_name) = agent.lock().await.attribution_fields();
        assert_eq!(
            provider_name, "<unconfigured>",
            "successor provider name untouched"
        );
        assert_eq!(model_name, "<unconfigured>", "successor model untouched");
        assert_eq!(
            agent.lock().await.temperature_for_test(),
            None,
            "successor temperature must not be overwritten by stale refresh"
        );
    }

    /// A provider-alias rename refresh must not rewrite the transient
    /// `model_provider` override of a session that replaced the one it
    /// captured.
    ///
    /// `migrate_model_provider_override` runs BEFORE the generation-checked
    /// `apply_model_provider` in the publication step. Without its own
    /// generation check, a stale rename refresh would write the new alias onto
    /// a same-ID successor (installed by `session/new` or ACP rehydration while
    /// the refresh was in flight), and the follow-up `apply_model_provider`
    /// would then correctly reject the stale provider tuple — leaving the
    /// successor holding an override it never requested, naming an alias its
    /// provider box was never built from.
    #[tokio::test]
    async fn migrate_model_provider_override_rejects_stale_generation() {
        let store = make_store(4);
        store
            .insert(
                "s".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let captured_gen = store.get_generation("s").await.unwrap();

        // Pin an explicit override on the original session, the state a
        // rename refresh would legitimately migrate.
        store
            .set_overrides(
                "s",
                SessionOverrides {
                    model_provider: Some("openai.before".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("override applies to the original session");

        // Replace the session under the same ID, as ACP rehydration does.
        store
            .insert(
                "s".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let successor_gen = store.get_generation("s").await.unwrap();
        assert_ne!(
            captured_gen, successor_gen,
            "harness invariant: the replacement must advance the generation, \
             otherwise this test proves nothing"
        );

        let migrated = store
            .migrate_model_provider_override("s", captured_gen, "openai.after".into())
            .await;
        assert!(
            !migrated,
            "a rename refresh holding the pre-replacement generation must be \
             rejected rather than writing the successor's override"
        );

        assert_eq!(
            store
                .get_overrides("s")
                .await
                .and_then(|o| o.model_provider),
            None,
            "the successor must keep its own (unset) override; the stale rename \
             must not leave it pointing at an alias it never requested"
        );

        // The same call with the successor's own generation is still accepted,
        // so the fence rejects staleness rather than disabling migration.
        let migrated_current = store
            .migrate_model_provider_override("s", successor_gen, "openai.after".into())
            .await;
        assert!(
            migrated_current,
            "a refresh that captured the current generation must still migrate"
        );
        assert_eq!(
            store
                .get_overrides("s")
                .await
                .and_then(|o| o.model_provider)
                .as_deref(),
            Some("openai.after")
        );
    }

    #[tokio::test]
    async fn apply_model_provider_applies_temperature_to_captured_agent() {
        let store = make_store(4);
        store
            .insert(
                "s".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let captured_gen = store.get_generation("s").await.unwrap();

        let applied = store
            .apply_model_provider(
                "s",
                captured_gen,
                test_model_provider_update(
                    "new-provider",
                    "new-model",
                    Some(Some(0.42)),
                    zeroclaw_config::schema::MultimodalConfig::default(),
                ),
            )
            .await;
        assert!(applied, "current generation must be accepted");

        let agent = store.get_agent("s").await.unwrap();
        let guard = agent.lock().await;
        let (_, provider_name, model_name) = guard.attribution_fields();
        assert_eq!(provider_name, "new-provider");
        assert_eq!(model_name, "new-model");
        assert_eq!(
            guard.temperature_for_test(),
            Some(0.42),
            "temperature must be set on the captured agent under the generation check"
        );
    }

    #[tokio::test]
    async fn apply_model_provider_applies_multimodal_policy_to_captured_agent() {
        let store = make_store(4);
        store
            .insert(
                "s".into(),
                RpcSession::new(make_agent(), "a", ".", crate::rpc::types::ChatMode::Chat),
            )
            .await
            .unwrap();
        let captured_gen = store.get_generation("s").await.unwrap();

        // A live refresh swaps the provider alongside a tightened
        // `[multimodal]` policy; the agent-side preparation pass must see the
        // same snapshot the provider boundary was built from, or a refresh
        // that lowers the caps leaves the agent counting against the old,
        // looser limits.
        let refreshed = zeroclaw_config::schema::MultimodalConfig {
            max_images: 1,
            max_image_size_mb: 1,
            ..Default::default()
        };

        let applied = store
            .apply_model_provider(
                "s",
                captured_gen,
                test_model_provider_update("new-provider", "new-model", None, refreshed),
            )
            .await;
        assert!(applied, "current generation must be accepted");

        let agent = store.get_agent("s").await.unwrap();
        let guard = agent.lock().await;
        assert_eq!(
            guard.multimodal_config_for_test().max_images,
            1,
            "max_images must be refreshed on the captured agent"
        );
        assert_eq!(
            guard.multimodal_config_for_test().max_image_size_mb,
            1,
            "max_image_size_mb must be refreshed on the captured agent"
        );
    }
}
