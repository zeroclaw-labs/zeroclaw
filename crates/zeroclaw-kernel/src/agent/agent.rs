use crate::agent::dispatcher::{NativeToolDispatcher, ToolDispatcher, XmlToolDispatcher};
use crate::agent::eval::AutoClassifyExt;
use crate::agent::execution_tree_budget::ExecutionTreeBudget;
use crate::agent::prompt::{
    InteractionContext, PromptContext, SystemPromptBuilder, append_timestamp_orientation,
};
use crate::approval::ApprovalManager;
use crate::live_config_authority::AgentExecutionCapability;
use crate::observability::{Observer, ObserverEvent};
use crate::platform;
use crate::ports::sop::{SopAuditHandle, SopEngineHandle};
use crate::security::SecurityPolicy;
use crate::security::ingress::{IngressPolicy, steering_policy};
use crate::tools::{self, Tool};
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;
use zeroclaw_api::ingress::IngressDecision;
use zeroclaw_config::schema::Config;
use zeroclaw_memory::{self, Memory, MemoryCategory};
#[cfg(test)]
use zeroclaw_providers::ChatRequest;
use zeroclaw_providers::{
    self, ChatMessage, ConversationMessage, ModelProvider, ToolResultMessage,
};

// Re-export TurnEvent from zeroclaw-types for backwards compatibility.
pub use zeroclaw_api::agent::TurnEvent;

/// The turn engine's single per-call limits authority. Aliased from the turn
/// module so the `Agent`, its builder, and `run_tool_call_loop` all thread one
/// type (see `crate::agent::turn::ContextLimitsResolver`).
use crate::agent::loop_::ContextLimitsResolver;

/// Provider handle, its `<type>.<alias>` reference, the resolved model name,
/// and the route resolver bound to that provider — the four values a session
/// needs to swap a model provider while keeping route-aware limits correct.
type SessionModelProvider = (
    Box<dyn ModelProvider>,
    String,
    String,
    Arc<zeroclaw_providers::router::ModelRouteResolver>,
);

struct TurnModelSelection {
    selector: String,
    allowed_provider_refs: Option<Arc<HashSet<String>>>,
}

/// The physical target and handle for one turn. Adapter-built routers continue
/// to decode the original selector; a supplied route provider receives its model.
struct ResolvedTurnRoute {
    dispatch_model: String,
    selected_route: zeroclaw_providers::router::ResolvedModelRoute,
    allowed_provider_refs: Option<Arc<HashSet<String>>>,
    provider: Option<Box<dyn ModelProvider>>,
}

/// [`build_session_model_provider`] with the provider obtained from
/// `capabilities`, resolved for `agent_alias` and `principal`. For session
/// surfaces (RPC) that swap a session's provider for a connection principal.
///
/// The reference and model are validated and resolved exactly as there; the
/// route resolver is derived from the same config routes the routed provider
/// is built from.
pub fn build_session_model_provider_with_capabilities(
    capabilities: &crate::composition::RuntimeCapabilities,
    config: &Config,
    agent_alias: &str,
    model_provider_ref: &str,
    model_override: Option<&str>,
    principal: Option<&zeroclaw_api::principal::PrincipalId>,
) -> Result<SessionModelProvider> {
    let SessionModel { model_name, .. } =
        resolve_session_model(config, model_provider_ref, model_override)?;
    let model_provider = capabilities.model_provider(&crate::composition::ProviderRequest {
        config,
        agent_alias,
        provider_ref: Some(model_provider_ref),
        model: Some(&model_name),
        principal,
    })?;
    let model_route_resolver = zeroclaw_providers::model_route_resolver(
        model_provider_ref,
        &config.model_routes,
        &model_name,
    );
    Ok((
        model_provider,
        model_provider_ref.to_string(),
        model_name,
        model_route_resolver,
    ))
}

/// A validated `<type>.<alias>` reference, its configured entry if any, and
/// the model a session on it serves.
struct SessionModel<'c> {
    family: String,
    alias: String,
    entry: Option<&'c zeroclaw_config::schema::ModelProviderConfig>,
    model_name: String,
}

/// Validate a `<type>.<alias>` reference and resolve the model a session on it
/// serves: the override when one is given, else the entry's configured model.
fn resolve_session_model<'c>(
    config: &'c Config,
    model_provider_ref: &str,
    model_override: Option<&str>,
) -> Result<SessionModel<'c>> {
    let (model_provider_name, model_provider_alias) = model_provider_ref
        .split_once('.')
        .map(|(t, a)| (t.to_string(), a.to_string()))
        .ok_or_else(|| {
            anyhow::Error::msg(format!(
                "model_provider reference `{model_provider_ref}` must be `<type>.<alias>`"
            ))
        })?;

    let entry = config
        .providers
        .models
        .find(&model_provider_name, &model_provider_alias);
    let model_name = model_override
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .or_else(|| {
            entry
                .and_then(|e| e.model.as_deref())
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(str::to_string)
        })
        .ok_or_else(|| {
            anyhow::Error::msg(format!(
                "model_provider `{model_provider_ref}` has no `model` configured and no model \
                 override was supplied"
            ))
        })?;
    Ok(SessionModel {
        family: model_provider_name,
        alias: model_provider_alias,
        entry,
        model_name,
    })
}

pub fn build_session_model_provider(
    config: &Config,
    model_provider_ref: &str,
    model_override: Option<&str>,
) -> Result<SessionModelProvider> {
    let SessionModel {
        family,
        alias,
        entry,
        model_name,
    } = resolve_session_model(config, model_provider_ref, model_override)?;

    let model_provider_runtime_options =
        zeroclaw_providers::provider_runtime_options_for_alias(config, &family, &alias);

    let (model_provider, model_route_resolver) =
        zeroclaw_providers::create_routed_model_provider_with_options_and_resolver(
            config,
            model_provider_ref,
            entry.and_then(|e| e.api_key.as_deref()),
            entry.and_then(|e| e.uri.as_deref()),
            &config.reliability,
            &config.model_routes,
            &model_name,
            &model_provider_runtime_options,
        )?;

    Ok((
        model_provider,
        model_provider_ref.to_string(),
        model_name,
        model_route_resolver,
    ))
}

/// Resolve the tool dispatcher with the same provider-capability fallback
/// used by fresh agent construction.
#[must_use]
pub fn tool_dispatcher_for_provider(
    agent_cfg: &zeroclaw_config::schema::AliasedAgentConfig,
    model_provider: &dyn ModelProvider,
    model: &str,
) -> Box<dyn ToolDispatcher> {
    match agent_cfg.resolved.tool_dispatcher.as_str() {
        "native" => Box::new(NativeToolDispatcher),
        "xml" => Box::new(XmlToolDispatcher),
        _ if model_provider
            .capabilities_for_model(model)
            .native_tool_calling =>
        {
            Box::new(NativeToolDispatcher)
        }
        _ => Box::new(XmlToolDispatcher),
    }
}

// Debug so a failing routing assertion can print which variant and which
// source it actually got; without it the test just says "assertion failed".
#[derive(Debug)]
pub(crate) enum RoutedApproval {
    /// Use this response. `decider` names the channel that answered, for audit
    /// attribution; `None` for a bridge-synthesized fail-closed deny.
    ///
    /// `source` says whether a human actually decided. `decider` cannot answer
    /// that on its own: it is also `None` when a single non-fan-out channel
    /// relays a real operator answer.
    Decided {
        response: zeroclaw_api::channel::ChannelApprovalResponse,
        decider: Option<String>,
        source: zeroclaw_api::channel::ApprovalSource,
    },
    /// Explicit `InheritOriginator` — defer to the originating-channel fan-out.
    Fallthrough,
}

pub(crate) async fn resolve_routed_approval(
    handles: &tools::PerToolChannelHandle,
    route: &zeroclaw_config::autonomy::ApprovalRoute,
    _recipient: &str,
    request: &zeroclaw_api::channel::ChannelApprovalRequest,
) -> RoutedApproval {
    let approver_recipient = route
        .approver_recipient
        .as_deref()
        .map(str::trim)
        .filter(|recipient| !recipient.is_empty());
    let approver: Option<(String, Arc<dyn zeroclaw_api::channel::Channel>)> = approver_recipient
        .and_then(|_| {
            handles
                .read()
                .iter()
                .find(|(name, _)| name.as_str() == route.approver_channel)
                .map(|(name, channel)| (name.clone(), Arc::clone(channel)))
        });

    // `source` is tracked alongside `reason` so the fail-closed deny below can
    // say WHY no operator decided, rather than leaving the caller to guess from
    // a missing decider.
    let (reason, source): (&str, zeroclaw_api::channel::ApprovalSource) =
        if let Some((channel_name, channel)) = approver {
            let approver_recipient = approver_recipient.unwrap_or_default();
            let dur = std::time::Duration::from_secs(route.timeout_secs.max(1));
            // Attributed, not legacy: if the approver channel synthesizes its own
            // `Some(Deny)` (its inner timeout firing before this outer one), that
            // is a runtime denial and must not be relabelled as the approver's
            // decision just because a response came back.
            match channel
                .request_approval_attributed_with_timeout(approver_recipient, request, dur)
                .await
            {
                Ok(Some(attributed)) if attributed.source.is_runtime_fail_closed() => (
                    "approver returned a runtime fail-closed response",
                    attributed.source,
                ),
                Ok(Some(attributed)) => {
                    return RoutedApproval::Decided {
                        response: attributed.response,
                        decider: Some(channel_name),
                        source: attributed.source,
                    };
                }
                Ok(None) => (
                    "approver returned no decision",
                    zeroclaw_api::channel::ApprovalSource::Unreachable,
                ),
                Err(_) => (
                    "approver channel unreachable",
                    zeroclaw_api::channel::ApprovalSource::Unreachable,
                ),
            }
        } else if approver_recipient.is_none() {
            (
                "approver recipient not configured",
                zeroclaw_api::channel::ApprovalSource::Unavailable,
            )
        } else {
            (
                "approver channel not registered",
                zeroclaw_api::channel::ApprovalSource::Unavailable,
            )
        };

    match route.on_no_approver {
        zeroclaw_config::autonomy::OnNoApprover::Deny => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "tool": request.tool_name,
                        "approver_channel": route.approver_channel,
                        "reason": reason,
                        "policy": "deny",
                    })),
                "approval route fail-closed: denying gated tool"
            );
            RoutedApproval::Decided {
                response: zeroclaw_api::channel::ChannelApprovalResponse::Deny,
                decider: None,
                // The runtime denied this, not a person. Carrying the specific
                // reason lets the tool result say so instead of reporting a
                // user denial that never happened.
                source,
            }
        }
        zeroclaw_config::autonomy::OnNoApprover::InheritOriginator => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "tool": request.tool_name,
                        "approver_channel": route.approver_channel,
                        "reason": reason,
                        "policy": "inherit-originator",
                    })),
                "approval route falling back to originating channel"
            );
            RoutedApproval::Fallthrough
        }
    }
}

pub(crate) struct RoutedApprovalChannel {
    handles: tools::PerToolChannelHandle,
    route: zeroclaw_config::autonomy::ApprovalRoute,
    origin: Option<Arc<dyn zeroclaw_api::channel::Channel>>,
}

impl RoutedApprovalChannel {
    pub(crate) fn new(
        handles: tools::PerToolChannelHandle,
        route: zeroclaw_config::autonomy::ApprovalRoute,
    ) -> Self {
        Self {
            handles,
            route,
            origin: None,
        }
    }

    fn with_origin(
        handles: tools::PerToolChannelHandle,
        route: zeroclaw_config::autonomy::ApprovalRoute,
        origin: Arc<dyn zeroclaw_api::channel::Channel>,
    ) -> Self {
        Self {
            handles,
            route,
            origin: Some(origin),
        }
    }
}

/// Build the route-aware approval channel used by channel-driven turns.
///
/// The returned trait object asks the configured approver first. Only an
/// explicit `inherit-originator` route policy delegates to `origin`; missing
/// or unavailable approvers under the default policy remain runtime denials.
pub fn routed_approval_channel(
    handles: tools::PerToolChannelHandle,
    route: zeroclaw_config::autonomy::ApprovalRoute,
    origin: Option<Arc<dyn zeroclaw_api::channel::Channel>>,
) -> Arc<dyn zeroclaw_api::channel::Channel> {
    match origin {
        Some(origin) => Arc::new(RoutedApprovalChannel::with_origin(handles, route, origin)),
        None => Arc::new(RoutedApprovalChannel::new(handles, route)),
    }
}

impl ::zeroclaw_api::attribution::Attributable for RoutedApprovalChannel {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Channel(::zeroclaw_api::attribution::ChannelKind::Cli)
    }
    fn alias(&self) -> &str {
        "approval-route"
    }
}

#[async_trait::async_trait]
impl zeroclaw_api::channel::Channel for RoutedApprovalChannel {
    fn name(&self) -> &str {
        "approval-route"
    }

    async fn send(&self, _message: &zeroclaw_api::channel::SendMessage) -> anyhow::Result<()> {
        Ok(())
    }

    async fn listen(
        &self,
        _tx: tokio::sync::mpsc::Sender<zeroclaw_api::channel::ChannelMessage>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// Non-attributed entry point: delegates to
    /// [`Self::request_approval_attributed`] and drops the attribution so the
    /// routing decision lives in exactly one place.
    async fn request_approval(
        &self,
        recipient: &str,
        request: &zeroclaw_api::channel::ChannelApprovalRequest,
    ) -> anyhow::Result<Option<zeroclaw_api::channel::ChannelApprovalResponse>> {
        Ok(self
            .request_approval_attributed(recipient, request)
            .await?
            .map(|attributed| attributed.response))
    }

    async fn request_approval_attributed(
        &self,
        recipient: &str,
        request: &zeroclaw_api::channel::ChannelApprovalRequest,
    ) -> anyhow::Result<Option<zeroclaw_api::channel::AttributedApprovalResponse>> {
        match resolve_routed_approval(&self.handles, &self.route, recipient, request).await {
            // The deciding approver's name travels on the response itself;
            // `None` for a bridge-synthesized fail-closed deny.
            //
            // Cross-crate construction: `AttributedApprovalResponse` is
            // `#[non_exhaustive]`, so struct-literal syntax is forbidden from
            // here. Build via the dedicated constructors.
            RoutedApproval::Decided {
                response,
                decider,
                source,
            } => Ok(Some(
                zeroclaw_api::channel::AttributedApprovalResponse::from_runtime(response, source)
                    .with_decider_opt(decider),
            )),
            RoutedApproval::Fallthrough => match self.origin.as_ref() {
                Some(origin) => match origin
                    .request_approval_attributed(recipient, request)
                    .await?
                {
                    Some(response) => Ok(Some(response)),
                    None => Ok(Some(
                        zeroclaw_api::channel::AttributedApprovalResponse::from_runtime(
                            zeroclaw_api::channel::ChannelApprovalResponse::Deny,
                            zeroclaw_api::channel::ApprovalSource::Unavailable,
                        ),
                    )),
                },
                // An explicit inherit-originator route with no usable origin
                // is still a routed approval failure, not a direct channel's
                // declaration that it lacks approval support.
                None => Ok(Some(
                    zeroclaw_api::channel::AttributedApprovalResponse::from_runtime(
                        zeroclaw_api::channel::ChannelApprovalResponse::Deny,
                        zeroclaw_api::channel::ApprovalSource::Unavailable,
                    ),
                )),
            },
        }
    }
}

#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
#[derive(Clone)]
pub struct TestTurnEntryPause {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[cfg(any(test, feature = "test-util"))]
impl TestTurnEntryPause {
    pub fn new() -> (Self, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        (
            Self {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            },
            entered,
            release,
        )
    }

    async fn wait(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }
}

#[derive(Debug)]
struct HistoryTrimNotice {
    dropped_messages: usize,
    dropped_turns: usize,
    kept_turns: usize,
    reason: String,
    retained_context: zeroclaw_api::agent::RetainedContextSnapshot,
}

impl HistoryTrimNotice {
    fn into_turn_event(self) -> TurnEvent {
        TurnEvent::HistoryTrimmed {
            dropped_messages: self.dropped_messages,
            dropped_turns: self.dropped_turns,
            kept_turns: self.kept_turns,
            reason: self.reason,
            // Message-limit trims carry no token accounting.
            token_budget: None,
            tokens_before: None,
            tokens_after: None,
            tokens_before_source: None,
            tokens_after_source: None,
            unsatisfiable_floor: None,
            retained_context: Some(self.retained_context),
        }
    }
}

/// Closes a lent steering receiver when dropped, so every exit from a
/// steered turn (including the turn future being dropped) refuses later
/// senders instead of accepting messages nobody will read.
struct CloseSteeringOnExit<'a>(
    Option<&'a mut tokio::sync::mpsc::Receiver<crate::agent::SteeringInput>>,
);

impl Drop for CloseSteeringOnExit<'_> {
    fn drop(&mut self) {
        if let Some(rx) = self.0.as_deref_mut() {
            rx.close();
        }
    }
}

async fn forward_history_trim_notice(
    event_tx: &tokio::sync::mpsc::Sender<TurnEvent>,
    notice: Option<HistoryTrimNotice>,
) {
    if let Some(notice) = notice {
        let _ = event_tx.send(notice.into_turn_event()).await;
    }
}

pub struct Agent {
    model_provider: Box<dyn ModelProvider>,
    /// Shared with the shell tool and RPC session admission; this is the
    /// immutable execution environment, not a cached authorization decision.
    forwarded_environment: Option<crate::tools::ForwardedEnvironment>,
    /// Sealed per-agent tool set. Stored as a [`crate::tools::scoped::ScopedToolRegistry`]
    /// so it can only be handed to the turn engine after passing through
    /// `assemble()` (the seal).
    tools: crate::tools::scoped::ScopedToolRegistry,
    memory: Arc<dyn Memory>,
    /// The security policy the memory-backed tools were assembled with. Kept so
    /// that [`Agent::route_memory_to_principal`] can rebuild those tools over a
    /// principal-scoped handle without re-deriving policy: session memory must
    /// follow its owner across the tools too, not only the `memory` field.
    memory_security: Arc<SecurityPolicy>,
    observer: Arc<dyn Observer>,
    prompt_builder: SystemPromptBuilder,
    tool_dispatcher: Box<dyn ToolDispatcher>,
    /// Stable half of the engine's memory-context injection policy
    /// (recall limit, relevance floor, budgets). Threaded into `ToolLoop`
    /// as `TurnMemory.cfg` on every turn.
    memory_inject_cfg: crate::agent::memory_inject::MemoryInjectConfig,
    config: zeroclaw_config::schema::AliasedAgentConfig,
    /// Resolves the structured-history turn limit from canonical config at use time.
    /// Daemon-backed sessions capture the shared live config handle so reloads
    /// affect existing sessions without duplicating config-derived state.
    structured_history_turn_limit_resolver: Option<Arc<dyn Fn() -> usize + Send + Sync>>,
    /// Resolves limits from canonical config for the provider/model route that
    /// is active when a turn starts. The route itself remains the source of truth.
    context_limits_resolver: Option<ContextLimitsResolver>,
    multimodal_config: zeroclaw_config::schema::MultimodalConfig,
    model_name: String,
    model_provider_name: String,
    temperature: Option<f64>,
    workspace_dir: std::path::PathBuf,
    /// Per-agent persona workspace (`<install>/agents/<alias>/workspace/`).
    /// Holds IDENTITY.md / SOUL.md / USER.md / AGENTS.md. Distinct from
    /// `workspace_dir`, which is the security sandbox root and can be the
    /// session cwd for IDE-driven sessions (ACP, gateway WS).
    agent_workspace_dir: std::path::PathBuf,
    identity_config: zeroclaw_config::schema::IdentityConfig,
    interaction_context: Option<InteractionContext>,
    skills: Vec<crate::ports::skills::Skill>,
    skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode,
    auto_save: bool,
    memory_session_id: Option<String>,
    history: Vec<ConversationMessage>,
    /// True only when `history` contains the synthetic trim breadcrumb inserted
    /// by this Agent. User text is never inferred to be synthetic by content.
    history_has_trim_breadcrumb: bool,
    history_trim_generation: u64,
    classification_config: zeroclaw_config::schema::QueryClassificationConfig,
    /// True while the configured baseline may be replaced by automatic routing.
    /// Explicit session and in-turn selection set this false.
    automatic_model_routing: bool,
    /// The exact immutable route table used by `model_provider` for hint
    /// dispatch. It is replaced atomically with the provider on model switch.
    model_route_resolver: Arc<zeroclaw_providers::router::ModelRouteResolver>,
    response_cache: Option<Arc<zeroclaw_memory::response_cache::ResponseCache>>,
    /// Pre-rendered security policy summary injected into the system prompt
    /// so the LLM knows the concrete constraints before making tool calls.
    security_summary: Option<String>,
    /// The agent's filesystem policy, stored so turns can apply the same
    /// read ledger the file tools apply (the no-vision image-marker gate).
    /// Always set by config-backed construction; configless test builders
    /// get `SecurityPolicy::default()` (whose `workspace_dir` is `.`), which
    /// fails that gate closed to a degrade.
    security: Arc<crate::security::SecurityPolicy>,
    /// Compatibility fallback for configless builders. When an
    /// `ApprovalManager` exists, its autonomy level remains canonical.
    autonomy_level: crate::security::AutonomyLevel,
    /// False for isolated / ACP sessions built with `exclude_memory: true`.
    /// Drives `PromptContext::inject_memory` so `IdentitySection` cannot pull
    /// `MEMORY.md` into the provider-visible system prompt for a session that
    /// advertises persistent-memory isolation. Set from the same builder value
    /// that installs `NoneMemory` and forces `auto_save` off.
    inject_memory: bool,
    /// The `## Project Context` text and its source-file manifest, captured on
    /// the first build that loads identity content and reused by this live
    /// `Agent`. This state is not persisted: a resumed session in a fresh agent
    /// reads the files again. Empty captures are retried on the next build.
    /// Even a deleted `BOOTSTRAP.md` stays in the snapshot until explicit
    /// [`Agent::reload_personality`] or a new agent, preserving the cache prefix.
    identity_snapshot: std::sync::OnceLock<crate::agent::prompt::IdentitySnapshot>,
    /// The shell this agent's runtime adapter will spawn, so the system
    /// prompt reports the dialect the agent actually executes under.
    /// `None` for a shell-less runtime.
    shell_profile: Option<zeroclaw_api::runtime_traits::ShellProfile>,
    /// Cross-channel HITL: resolved from the active risk profile's
    /// `approval_route`. When set, the per-turn approval bridge asks the named
    /// approver channel (bounded + fail-closed) instead of the originating
    /// fan-out. `None` ⇒ today's behavior.
    approval_route: Option<zeroclaw_config::autonomy::ApprovalRoute>,
    /// Activated MCP tools for deferred loading mode.
    /// When MCP deferred loading is enabled, tools are activated via `tool_search`
    /// and stored here for lookup during tool execution.
    activated_tools: Option<Arc<std::sync::Mutex<crate::tools::ActivatedToolSet>>>,
    tool_search: Option<Arc<crate::tools::ToolSearchTool>>,
    /// The principal whose private memory plane `memory` is pinned to, set by
    /// `route_memory_to_principal` at session construction. `None` = the
    /// shared/legacy handle (the shared operator's sessions).
    memory_principal: Option<zeroclaw_api::memory_traits::PrincipalScope>,
    /// MCP pinned resources, read once at construction from each server's
    /// `pinned_resources` and provenance-wrapped (`trust="untrusted-external"`).
    /// Kept as attributed blocks rather than pre-rendered text so a later
    /// principal tool narrowing can withdraw a block whose `<server>__<uri>`
    /// key the selector no longer names; `build_system_prompt` renders what
    /// remains. Empty when no pins are configured, all were skipped, or all
    /// were pruned.
    mcp_pinned: Vec<zeroclaw_tools::mcp_context::PinnedResourceBlock>,
    mcp_deferred_section: String,
    /// Hook runner for tool-call auditing and lifecycle side effects.
    hook_runner: Option<Arc<crate::hooks::HookRunner>>,
    /// Approval manager for direct Agent execution paths such as ACP.
    approval_manager: Option<Arc<ApprovalManager>>,
    /// Agent alias, retained for opening attribution spans at external turn
    /// call sites (ACP, gateway WS) where the alias is otherwise unavailable.
    agent_alias: String,
    channel_handles: AgentChannelHandles,
    /// Per-session cache for resolved local image data URIs, threaded into
    /// the turn loop so each unique local image file is read + base64-encoded
    /// at most once per session even though the multimodal pipeline re-walks
    /// the full conversation history on every turn and tool iteration.
    image_cache: zeroclaw_providers::multimodal::LocalImageCache,
    /// Route-local provider replay state; canonical history remains untouched.
    provider_image_state: crate::agent::turn::ProviderImageState,
    provider_switch_config: Option<ProviderSwitchConfig>,
    /// The capabilities a capability-built agent was constructed from, and
    /// the principal it resolves for. A model switch asks their provider
    /// source for the new provider, and a cross-agent SOP step re-assembles
    /// through them. `None` on an agent built by a compatibility adapter or
    /// directly through the builder, which keeps the config-snapshot rebuild.
    supplied_capabilities: Option<crate::composition::BoundCapabilities>,
    /// The generation cell the context-limits resolver reads. Direct ACP/WS
    /// agents retain their construction generation until reconnect; callers
    /// with an acknowledged live-refresh transaction may republish it together
    /// with `provider_switch_config.config` through `sync_config_generation`.
    config_generation: Option<ConfigGeneration>,
    /// Channel name stamped onto observer events to identify the calling surface
    /// (e.g. "agent", "wss", "gateway"). Defaults to "agent" for direct Agent callers.
    channel_name: String,
    #[cfg(any(test, feature = "test-util"))]
    turn_datetime: Option<Arc<dyn Fn() -> chrono::DateTime<chrono::Local> + Send + Sync>>,
    #[cfg(any(test, feature = "test-util"))]
    turn_entry_pause: Option<TestTurnEntryPause>,
    /// Concrete delegate registered in this Agent's tool set. Owned sessions
    /// bind their principal to it before delegation can construct child tools,
    /// and RPC admission binds its child builders to the caller's live
    /// admission resolver without reconstructing a second tool or copying
    /// authorization policy.
    #[doc(hidden)]
    pub delegate_tool: Option<Arc<crate::tools::DelegateTool>>,
}

impl Drop for Agent {
    fn drop(&mut self) {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_category(::zeroclaw_log::EventCategory::Agent)
                .with_attrs(::serde_json::json!({
                    "model_provider": self.model_provider_name,
                    "model": self.model_name,
                    "history_messages_freed": self.history.len(),
                })),
            "Agent dropped; conversation history and per-session state freed"
        );
    }
}

#[derive(Debug)]
pub struct StreamedTurnSuccess {
    pub response: String,
    pub new_messages: Vec<ConversationMessage>,
    /// Provider profile that served the final round.
    pub provider_name: String,
    /// Model that served the final round.
    pub model: String,
    /// Capacity + proactive-trim budget for the route that actually served the
    /// final LLM call. Sourced from the loop's served-route sink so a per-call
    /// vision switch is reflected here even when the provider returned no usage;
    /// consumers publish the terminal context snapshot from this pair. `None`
    /// only when no call was served (e.g. an immediate cache hit).
    pub final_context_limits: Option<zeroclaw_config::schema::ResolvedContextLimits>,
    /// Display-only accepted safeguard attribution. Callers choose the
    /// transport presentation; `new_messages` remains undecorated.
    pub safeguard_fallback: Option<zeroclaw_providers::SafeguardFallbackNotice>,
}

#[derive(Debug)]
pub struct StreamedTurnError {
    pub error: anyhow::Error,
    pub committed_response: String,
    pub new_messages: Vec<ConversationMessage>,
}

/// The one config generation an agent dispatches from. Provider rebuilding
/// (`try_apply_model_switch`) and context-limit resolution
/// (`context_limits_for_route`) both read this cell, so a route, the provider
/// box serving it, and the capacity/budget reported for it can never describe
/// different generations. Callers with an acknowledged refresh transaction
/// may republish it; direct ACP/WS agents pin it until reconnect.
pub type ConfigGeneration =
    std::sync::Arc<parking_lot::RwLock<std::sync::Arc<zeroclaw_config::schema::Config>>>;

/// How a snapshot or live-config constructor obtains its capabilities.
enum CapabilityBinding {
    /// Build the config-backed set from the construction snapshot: the
    /// compatibility adapter.
    ConfigBacked,
    /// Use the caller's capabilities, resolving for `principal`.
    Supplied {
        capabilities: crate::composition::RuntimeCapabilities,
        principal: Option<zeroclaw_api::principal::PrincipalId>,
    },
}

/// Where an agent constructor's capabilities came from.
#[derive(Clone, Copy)]
enum CapabilityOrigin<'a> {
    /// An old entry point built the config-backed set. The agent keeps the
    /// config-snapshot model-switch rebuild it always had.
    Adapter,
    /// The caller supplied the capabilities, and the principal to resolve for.
    Supplied {
        principal: Option<&'a zeroclaw_api::principal::PrincipalId>,
    },
}

impl<'a> CapabilityOrigin<'a> {
    /// The principal the constructor resolves for: the supplied one, or
    /// none on the adapter path.
    fn principal(self) -> Option<&'a zeroclaw_api::principal::PrincipalId> {
        match self {
            CapabilityOrigin::Supplied { principal } => principal,
            CapabilityOrigin::Adapter => None,
        }
    }
}

#[derive(Clone, Default)]
pub struct ProviderSwitchConfig {
    pub config: Option<std::sync::Arc<zeroclaw_config::schema::Config>>,
    /// Live shared config used by tools whose security policy must reflect the
    /// next dispatch even when model/provider state remains generation-pinned.
    pub live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    /// Live shared config this snapshot is refreshed from when the caller owns
    /// an acknowledged model-generation refresh transaction. `None` for
    /// one-shot/test agents and direct ACP/WS agents pinned until reconnect.
    pub live: Option<zeroclaw_config::live::LiveConfigHandle>,
}

impl std::fmt::Debug for ProviderSwitchConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderSwitchConfig")
            .field("config", &self.config)
            .field(
                "live_config",
                &self.live_config.as_ref().map(|_| "LiveConfigHandle"),
            )
            .field("live", &self.live.as_ref().map(|_| "LiveConfigHandle"))
            .finish()
    }
}

/// Bundle of late-bound channel-map handles owned by an Agent. Cloning is
/// cheap (Arc clones); the underlying maps are shared with the live tools.
#[derive(Clone, Default)]
pub struct AgentChannelHandles {
    pub ask_user: Option<tools::PerToolChannelHandle>,
    pub channel_room: Option<tools::PerToolChannelHandle>,
    pub reaction: tools::PerToolChannelHandle,
    pub poll: Option<tools::PerToolChannelHandle>,
    pub escalate: Option<tools::PerToolChannelHandle>,
}

impl AgentChannelHandles {
    /// Return references to all populated per-tool channel handles.
    fn populated_handles(&self) -> Vec<Option<&tools::PerToolChannelHandle>> {
        vec![
            self.ask_user.as_ref(),
            self.channel_room.as_ref(),
            Some(&self.reaction),
            self.poll.as_ref(),
            self.escalate.as_ref(),
        ]
    }

    /// Register a channel into every populated handle so all channel-driven
    /// tools can resolve it by name.
    pub fn register_channel(
        &self,
        name: impl Into<String>,
        channel: Arc<dyn zeroclaw_api::channel::Channel>,
    ) {
        let name = name.into();
        for handle in self.populated_handles().into_iter().flatten() {
            handle.write().insert(name.clone(), Arc::clone(&channel));
        }
    }

    /// Remove a channel from every populated handle (used on session/stop).
    pub fn unregister_channel(&self, name: &str) {
        for handle in self.populated_handles().into_iter().flatten() {
            handle.write().remove(name);
        }
    }

    /// Look up a registered channel by name from any populated channel map.
    pub fn get_channel(&self, name: &str) -> Option<Arc<dyn zeroclaw_api::channel::Channel>> {
        for handle in self.populated_handles().into_iter().flatten() {
            if let Some(channel) = handle.read().get(name) {
                return Some(Arc::clone(channel));
            }
        }
        None
    }
}

pub struct AgentBuilder {
    model_provider: Option<Box<dyn ModelProvider>>,
    tools: Option<crate::tools::scoped::ScopedToolRegistry>,
    memory: Option<Arc<dyn Memory>>,
    memory_security: Option<Arc<SecurityPolicy>>,
    observer: Option<Arc<dyn Observer>>,
    prompt_builder: Option<SystemPromptBuilder>,
    tool_dispatcher: Option<Box<dyn ToolDispatcher>>,
    memory_inject_cfg: Option<crate::agent::memory_inject::MemoryInjectConfig>,
    config: Option<zeroclaw_config::schema::AliasedAgentConfig>,
    structured_history_turn_limit_resolver: Option<Arc<dyn Fn() -> usize + Send + Sync>>,
    context_limits_resolver: Option<ContextLimitsResolver>,
    multimodal_config: Option<zeroclaw_config::schema::MultimodalConfig>,
    model_name: Option<String>,
    model_provider_name: Option<String>,
    temperature: Option<f64>,
    workspace_dir: Option<std::path::PathBuf>,
    agent_workspace_dir: Option<std::path::PathBuf>,
    identity_config: Option<zeroclaw_config::schema::IdentityConfig>,
    interaction_context: Option<InteractionContext>,
    skills: Option<Vec<crate::ports::skills::Skill>>,
    skills_prompt_mode: Option<zeroclaw_config::schema::SkillsPromptInjectionMode>,
    auto_save: Option<bool>,
    memory_session_id: Option<String>,
    classification_config: Option<zeroclaw_config::schema::QueryClassificationConfig>,
    model_route_resolver: Option<Arc<zeroclaw_providers::router::ModelRouteResolver>>,
    allowed_tools: Option<Vec<String>>,
    response_cache: Option<Arc<zeroclaw_memory::response_cache::ResponseCache>>,
    security_summary: Option<String>,
    security: Option<Arc<crate::security::SecurityPolicy>>,
    autonomy_level: Option<crate::security::AutonomyLevel>,
    shell_profile: Option<zeroclaw_api::runtime_traits::ShellProfile>,
    approval_route: Option<zeroclaw_config::autonomy::ApprovalRoute>,
    activated_tools: Option<Arc<std::sync::Mutex<crate::tools::ActivatedToolSet>>>,
    mcp_pinned: Vec<zeroclaw_tools::mcp_context::PinnedResourceBlock>,
    mcp_deferred_section: Option<String>,
    hook_runner: Option<Arc<crate::hooks::HookRunner>>,
    approval_manager: Option<Arc<ApprovalManager>>,
    agent_alias: Option<String>,
    channel_name: Option<String>,
    exclude_memory: bool,
    provider_switch_config: Option<ProviderSwitchConfig>,
    supplied_capabilities: Option<crate::composition::BoundCapabilities>,
    config_generation: Option<ConfigGeneration>,
    #[cfg(any(test, feature = "test-util"))]
    turn_datetime: Option<Arc<dyn Fn() -> chrono::DateTime<chrono::Local> + Send + Sync>>,
    #[cfg(any(test, feature = "test-util"))]
    turn_entry_pause: Option<TestTurnEntryPause>,
    delegate_tool: Option<Arc<crate::tools::DelegateTool>>,
}

impl Default for AgentBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Key given to a pinned section supplied through the deprecated
/// [`AgentBuilder::mcp_pinned_section`]. It is deliberately not a legal
/// `<server>__<uri>` tool name, so a principal's allowed-tool list can never
/// contain it and `Agent::narrow_to_principal_tools` always prunes the block.
const UNATTRIBUTED_PINNED_KEY: &str = "\0unattributed-pinned-section";

impl AgentBuilder {
    pub fn new() -> Self {
        Self {
            model_provider: None,
            tools: None,
            memory: None,
            memory_security: None,
            observer: None,
            prompt_builder: None,
            tool_dispatcher: None,
            memory_inject_cfg: None,
            config: None,
            structured_history_turn_limit_resolver: None,
            context_limits_resolver: None,
            multimodal_config: None,
            model_name: None,
            model_provider_name: None,
            temperature: None,
            workspace_dir: None,
            agent_workspace_dir: None,
            identity_config: None,
            interaction_context: None,
            skills: None,
            skills_prompt_mode: None,
            auto_save: None,
            memory_session_id: None,
            classification_config: None,
            model_route_resolver: None,
            allowed_tools: None,
            response_cache: None,
            security_summary: None,
            security: None,
            autonomy_level: None,
            shell_profile: None,
            approval_route: None,
            activated_tools: None,
            mcp_pinned: Vec::new(),
            mcp_deferred_section: None,
            hook_runner: None,
            approval_manager: None,
            agent_alias: None,
            channel_name: None,
            config_generation: None,
            exclude_memory: false,
            provider_switch_config: None,
            supplied_capabilities: None,
            #[cfg(any(test, feature = "test-util"))]
            turn_datetime: None,
            #[cfg(any(test, feature = "test-util"))]
            turn_entry_pause: None,
            delegate_tool: None,
        }
    }

    pub fn model_provider(mut self, model_provider: Box<dyn ModelProvider>) -> Self {
        self.model_provider = Some(model_provider);
        self
    }

    /// Set the agent's sealed tool set. Production callers obtain the
    /// [`crate::tools::scoped::ScopedToolRegistry`] from
    /// `ScopedToolRegistry::assemble(...)` (the `.registry` field of its
    /// output); raw `Vec<Box<dyn Tool>>` fixtures use
    /// `ScopedToolRegistry::from_raw_for_test`, available to this crate's unit
    /// tests and, via the dev-only `test-util` feature, to other crates' test
    /// builds. [`Self::build`] applies the `allowed_tools` and ACP
    /// memory-strip filters on top of the sealed set.
    pub fn tools(mut self, tools: crate::tools::scoped::ScopedToolRegistry) -> Self {
        self.tools = Some(tools);
        self
    }

    pub fn memory(mut self, memory: Arc<dyn Memory>) -> Self {
        self.memory = Some(memory);
        self
    }

    /// The security policy the memory tools were assembled with, retained so a
    /// later `route_memory_to_principal` can rebind those tools to the routed
    /// handle. Defaults to a permissive policy if unset (test builders); the
    /// production constructor always supplies the agent's real policy.
    pub fn memory_security(mut self, security: Arc<SecurityPolicy>) -> Self {
        self.memory_security = Some(security);
        self
    }

    pub fn observer(mut self, observer: Arc<dyn Observer>) -> Self {
        self.observer = Some(observer);
        self
    }

    pub fn prompt_builder(mut self, prompt_builder: SystemPromptBuilder) -> Self {
        self.prompt_builder = Some(prompt_builder);
        self
    }

    pub fn tool_dispatcher(mut self, tool_dispatcher: Box<dyn ToolDispatcher>) -> Self {
        self.tool_dispatcher = Some(tool_dispatcher);
        self
    }

    /// Stable half of the engine's memory-context injection policy. When
    /// unset, defaults preserve the legacy loader shape (recall limit 5,
    /// the schema-default relevance floor).
    pub fn memory_inject_cfg(
        mut self,
        cfg: crate::agent::memory_inject::MemoryInjectConfig,
    ) -> Self {
        self.memory_inject_cfg = Some(cfg);
        self
    }

    pub fn config(mut self, config: zeroclaw_config::schema::AliasedAgentConfig) -> Self {
        self.config = Some(config);
        self
    }

    fn structured_history_turn_limit_resolver(
        mut self,
        resolver: Arc<dyn Fn() -> usize + Send + Sync>,
    ) -> Self {
        self.structured_history_turn_limit_resolver = Some(resolver);
        self
    }

    fn context_limits_resolver(mut self, resolver: ContextLimitsResolver) -> Self {
        self.context_limits_resolver = Some(resolver);
        self
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn structured_max_history_turns(self, max: usize) -> Self {
        self.structured_history_turn_limit_resolver(Arc::new(move || max))
    }

    pub fn multimodal_config(
        mut self,
        multimodal_config: zeroclaw_config::schema::MultimodalConfig,
    ) -> Self {
        self.multimodal_config = Some(multimodal_config);
        self
    }

    pub fn model_name(mut self, model_name: String) -> Self {
        self.model_name = Some(model_name);
        self
    }

    pub fn model_provider_name(mut self, name: String) -> Self {
        self.model_provider_name = Some(name);
        self
    }

    pub fn temperature(mut self, temperature: Option<f64>) -> Self {
        self.temperature = temperature;
        self
    }

    pub fn workspace_dir(mut self, workspace_dir: std::path::PathBuf) -> Self {
        self.workspace_dir = Some(workspace_dir);
        self
    }

    pub fn agent_workspace_dir(mut self, agent_workspace_dir: std::path::PathBuf) -> Self {
        self.agent_workspace_dir = Some(agent_workspace_dir);
        self
    }

    pub fn identity_config(
        mut self,
        identity_config: zeroclaw_config::schema::IdentityConfig,
    ) -> Self {
        self.identity_config = Some(identity_config);
        self
    }

    pub fn interaction_context(mut self, interaction: Option<InteractionContext>) -> Self {
        self.interaction_context = interaction;
        self
    }

    pub fn skills(mut self, skills: Vec<crate::ports::skills::Skill>) -> Self {
        self.skills = Some(skills);
        self
    }

    pub fn skills_prompt_mode(
        mut self,
        skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode,
    ) -> Self {
        self.skills_prompt_mode = Some(skills_prompt_mode);
        self
    }

    pub fn auto_save(mut self, auto_save: bool) -> Self {
        self.auto_save = Some(auto_save);
        self
    }

    pub fn memory_session_id(mut self, memory_session_id: Option<String>) -> Self {
        self.memory_session_id = memory_session_id;
        self
    }

    pub fn classification_config(
        mut self,
        classification_config: zeroclaw_config::schema::QueryClassificationConfig,
    ) -> Self {
        self.classification_config = Some(classification_config);
        self
    }

    pub fn model_route_resolver(
        mut self,
        model_route_resolver: Arc<zeroclaw_providers::router::ModelRouteResolver>,
    ) -> Self {
        self.model_route_resolver = Some(model_route_resolver);
        self
    }

    pub fn allowed_tools(mut self, allowed_tools: Option<Vec<String>>) -> Self {
        self.allowed_tools = allowed_tools;
        self
    }

    pub fn response_cache(
        mut self,
        cache: Option<Arc<zeroclaw_memory::response_cache::ResponseCache>>,
    ) -> Self {
        self.response_cache = cache;
        self
    }

    pub fn security_summary(mut self, summary: Option<String>) -> Self {
        self.security_summary = summary;
        self
    }

    /// Set the agent's filesystem policy. Config-backed construction passes
    /// the same `Arc<SecurityPolicy>` the agent's file tools were built
    /// with, so the no-vision image-marker gate applies the identical read
    /// ledger. Unset builders get `SecurityPolicy::default()`, whose
    /// `workspace_dir` is `.` (the process cwd).
    pub fn security(mut self, security: Arc<crate::security::SecurityPolicy>) -> Self {
        self.security = Some(security);
        self
    }

    /// Set the prompt autonomy fallback used only when no `ApprovalManager`
    /// is attached. Retained for compatibility with existing builder users.
    pub fn autonomy_level(mut self, level: crate::security::AutonomyLevel) -> Self {
        self.autonomy_level = Some(level);
        self
    }

    /// Set the shell reported in the system prompt.
    ///
    /// Pass `RuntimeAdapter::shell_profile()` from the same adapter the
    /// agent's tools were built with, so the prompt cannot name a shell other
    /// than the one that will execute. Unset means no shell is reported.
    pub fn shell_profile(
        mut self,
        profile: Option<zeroclaw_api::runtime_traits::ShellProfile>,
    ) -> Self {
        self.shell_profile = profile;
        self
    }

    pub fn approval_route(
        mut self,
        route: Option<zeroclaw_config::autonomy::ApprovalRoute>,
    ) -> Self {
        self.approval_route = route;
        self
    }

    pub fn activated_tools(
        mut self,
        activated: Option<Arc<std::sync::Mutex<tools::ActivatedToolSet>>>,
    ) -> Self {
        self.activated_tools = activated;
        self
    }

    pub fn mcp_pinned_blocks(
        mut self,
        blocks: Vec<zeroclaw_tools::mcp_context::PinnedResourceBlock>,
    ) -> Self {
        self.mcp_pinned = blocks;
        self
    }

    /// Compatibility setter for callers built against the pre-attribution
    /// signature, which took the rendered section as one string.
    ///
    /// The string carries no `<server>__<uri>` attribution, so it cannot be
    /// matched against a principal's allowed tool names. Restoring it as plain
    /// text would let construction-time content outlive a narrowing that no
    /// longer grants it, which is the leak the attributed blocks exist to
    /// close. It is therefore wrapped in a block keyed with
    /// `UNATTRIBUTED_PINNED_KEY`, a name no allowed-tool list can contain,
    /// so `narrow_to_principal_tools` prunes it on the first narrowing. A
    /// caller that never narrows (the unscoped constructions this setter
    /// exists for) sees the section exactly as before.
    ///
    /// Prefer [`Self::mcp_pinned_blocks`]: it keeps content revocable per
    /// resource instead of dropping all of it at the first narrowing.
    #[deprecated(
        note = "pass attributed blocks via mcp_pinned_blocks; an unattributed section is pruned whenever a principal selector narrows the session"
    )]
    pub fn mcp_pinned_section(mut self, section: Option<String>) -> Self {
        self.mcp_pinned = section
            .filter(|rendered| !rendered.trim().is_empty())
            .map(
                |rendered| zeroclaw_tools::mcp_context::PinnedResourceBlock {
                    key: UNATTRIBUTED_PINNED_KEY.to_string(),
                    rendered,
                },
            )
            .into_iter()
            .collect();
        self
    }

    pub fn mcp_deferred_section(mut self, section: Option<String>) -> Self {
        self.mcp_deferred_section = section;
        self
    }

    pub fn hook_runner(mut self, runner: Option<Arc<crate::hooks::HookRunner>>) -> Self {
        self.hook_runner = runner;
        self
    }

    pub fn approval_manager(mut self, manager: Option<Arc<ApprovalManager>>) -> Self {
        self.approval_manager = manager;
        self
    }

    /// Set the agent alias used for turn-span attribution.
    pub fn agent_alias(mut self, alias: String) -> Self {
        self.agent_alias = Some(alias);
        self
    }

    pub fn channel_name(mut self, name: String) -> Self {
        self.channel_name = Some(name);
        self
    }

    /// Retain the concrete delegate for principal binding at session routing
    /// and for binding its child builders to live RPC admission.
    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn delegate_tool_for_test(
        mut self,
        delegate_tool: Option<Arc<crate::tools::DelegateTool>>,
    ) -> Self {
        self.delegate_tool = delegate_tool;
        self
    }

    fn delegate_tool(mut self, delegate_tool: Option<Arc<crate::tools::DelegateTool>>) -> Self {
        self.delegate_tool = delegate_tool;
        self
    }

    #[cfg(test)]
    fn turn_datetime<F>(mut self, provider: F) -> Self
    where
        F: Fn() -> chrono::DateTime<chrono::Local> + Send + Sync + 'static,
    {
        self.turn_datetime = Some(Arc::new(provider));
        self
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn test_turn_entry_pause(mut self, pause: TestTurnEntryPause) -> Self {
        self.turn_entry_pause = Some(pause);
        self
    }

    pub fn exclude_memory(mut self, exclude: bool) -> Self {
        self.exclude_memory = exclude;
        self
    }

    pub fn provider_switch_config(mut self, cfg: ProviderSwitchConfig) -> Self {
        self.provider_switch_config = Some(cfg);
        self
    }

    /// Mark the agent as built from supplied capabilities: model switches ask
    /// their provider source, and cross-agent SOP steps re-assemble through
    /// them, all for the bound principal.
    pub fn supplied_capabilities(mut self, bound: crate::composition::BoundCapabilities) -> Self {
        self.supplied_capabilities = Some(bound);
        self
    }

    /// Install the generation cell that provider rebuilding and context-limit
    /// resolution both read. Callers that supply one MUST derive the agent's
    /// `context_limits_resolver` from the SAME cell (see
    /// `Agent::context_generation_limits_resolver`); otherwise limits can be
    /// resolved from a config generation the provider box was not built from.
    pub fn config_generation(mut self, generation: ConfigGeneration) -> Self {
        self.config_generation = Some(generation);
        self
    }

    pub fn build(self) -> Result<Agent> {
        let mut tools = self.tools.ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"missing_field": "tools"})),
                "AgentBuilder::build missing required field"
            );
            anyhow::Error::msg("tools are required")
        })?;
        let allowed = self.allowed_tools.clone();
        if let Some(ref allow_list) = allowed {
            tools.retain(|t| allow_list.iter().any(|name| name == t.name()));
        }

        // ACP sessions exclude persistent memory: strip memory tools,
        // replace the backend with NoneMemory, and force auto_save off.
        let exclude_memory = self.exclude_memory;
        if exclude_memory {
            tools.retain(|t| !zeroclaw_tools::MEMORY_TOOL_NAMES.contains(&t.name()));
        }

        let memory: Arc<dyn Memory> = if exclude_memory {
            Arc::new(zeroclaw_memory::NoneMemory::new("none"))
        } else {
            self.memory.ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"missing_field": "memory"})),
                    "AgentBuilder::build missing required field"
                );
                anyhow::Error::msg("memory is required")
            })?
        };
        let config = self.config.unwrap_or_default();
        let model_name = self.model_name.unwrap_or_else(|| "<unconfigured>".into());
        let model_provider_name = self
            .model_provider_name
            .unwrap_or_else(|| "<unconfigured>".into());
        let model_route_resolver = self.model_route_resolver.unwrap_or_else(|| {
            Arc::new(zeroclaw_providers::router::ModelRouteResolver::new(
                Vec::new(),
                model_provider_name.clone(),
                model_name.clone(),
            ))
        });

        Ok(Agent {
            model_provider: self.model_provider.ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"missing_field": "model_provider"})),
                    "AgentBuilder::build missing required field"
                );
                anyhow::Error::msg("model_provider is required")
            })?,
            tools,
            forwarded_environment: None,
            memory: memory.clone(),
            memory_security: self
                .memory_security
                .unwrap_or_else(|| Arc::new(SecurityPolicy::default())),
            observer: self.observer.ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"missing_field": "observer"})),
                    "AgentBuilder::build missing required field"
                );
                anyhow::Error::msg("observer is required")
            })?,
            prompt_builder: self
                .prompt_builder
                .unwrap_or_else(SystemPromptBuilder::with_defaults),
            tool_dispatcher: self.tool_dispatcher.ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"missing_field": "tool_dispatcher"})),
                    "AgentBuilder::build missing required field"
                );
                anyhow::Error::msg("tool_dispatcher is required")
            })?,
            memory_inject_cfg: self.memory_inject_cfg.unwrap_or_else(|| {
                crate::agent::memory_inject::MemoryInjectConfig::from_memory_config(
                    &zeroclaw_config::schema::MemoryConfig::default(),
                    crate::agent::memory_inject::DEFAULT_RECALL_LIMIT,
                )
            }),
            config,
            structured_history_turn_limit_resolver: self.structured_history_turn_limit_resolver,
            context_limits_resolver: self.context_limits_resolver,
            multimodal_config: self.multimodal_config.unwrap_or_default(),
            model_name,
            model_provider_name,
            temperature: self.temperature,
            // Default for test callers that don't call workspace_dir().
            workspace_dir: self
                .workspace_dir
                .clone()
                .unwrap_or_else(|| std::path::PathBuf::from(".")),
            agent_workspace_dir: self.agent_workspace_dir.unwrap_or_else(|| {
                self.workspace_dir
                    .clone()
                    .unwrap_or_else(|| std::path::PathBuf::from("."))
            }),
            identity_config: self.identity_config.unwrap_or_default(),
            interaction_context: self.interaction_context,
            skills: self.skills.unwrap_or_default(),
            skills_prompt_mode: self.skills_prompt_mode.unwrap_or_default(),
            auto_save: if exclude_memory {
                false
            } else {
                self.auto_save.unwrap_or(false)
            },
            memory_session_id: self.memory_session_id,
            history: Vec::new(),
            history_has_trim_breadcrumb: false,
            history_trim_generation: 0,
            classification_config: self.classification_config.unwrap_or_default(),
            automatic_model_routing: true,
            model_route_resolver,
            response_cache: self.response_cache,
            security_summary: self.security_summary,
            // Configless (test) builders have no policy to store; the default
            // (workspace_dir ".") is only a placeholder so the field is never
            // absent, and the no-vision marker gate fails closed under it.
            security: self
                .security
                .unwrap_or_else(|| Arc::new(crate::security::SecurityPolicy::default())),
            approval_route: self.approval_route,
            autonomy_level: self
                .autonomy_level
                .unwrap_or(crate::security::AutonomyLevel::Supervised),
            // One policy, one source: the same `exclude_memory` that strips
            // memory tools and installs `NoneMemory` also withholds MEMORY.md
            // from the prompt.
            inject_memory: !exclude_memory,
            identity_snapshot: std::sync::OnceLock::new(),
            shell_profile: self.shell_profile,
            activated_tools: self.activated_tools,
            tool_search: None,
            memory_principal: None,
            mcp_pinned: self.mcp_pinned,
            mcp_deferred_section: self.mcp_deferred_section.unwrap_or_default(),
            hook_runner: self.hook_runner,
            approval_manager: self.approval_manager,
            agent_alias: self.agent_alias.unwrap_or_default(),
            channel_handles: AgentChannelHandles::default(),
            image_cache: zeroclaw_providers::multimodal::LocalImageCache::new(),
            provider_image_state: crate::agent::turn::ProviderImageState::default(),
            config_generation: self.config_generation,
            provider_switch_config: self.provider_switch_config,
            supplied_capabilities: self.supplied_capabilities,
            channel_name: self.channel_name.unwrap_or_else(|| "agent".to_string()),
            #[cfg(any(test, feature = "test-util"))]
            turn_datetime: self.turn_datetime,
            #[cfg(any(test, feature = "test-util"))]
            turn_entry_pause: self.turn_entry_pause,
            delegate_tool: self.delegate_tool,
        })
    }
}

/// Identifies the single message in a replayed buffer that actually
/// received the provider-only recalled-memory preamble. The injector
/// targets one message (the last user message at injection time); every
/// other buffer a turn replays is either a pre-injection clone that never
/// contained the preamble or a slice positioned after it. Callers pass the
/// target only for the mutated history buffer, at the index the injected
/// message holds within the exact slice being replayed — never for
/// uninjected clones, which must replay byte-for-byte.
struct MemoryPreambleTarget<'a> {
    preamble: &'a str,
    index: usize,
}

impl Agent {
    pub fn builder() -> AgentBuilder {
        AgentBuilder::new()
    }

    /// Install a deterministic clock for downstream test fixtures.
    ///
    /// This method is available only to the crate's own tests or when the
    /// dev-only `test-util` feature is enabled. Production builds always use
    /// the live local clock.
    #[cfg(any(test, feature = "test-util"))]
    pub fn set_turn_datetime_for_test<F>(&mut self, provider: F)
    where
        F: Fn() -> chrono::DateTime<chrono::Local> + Send + Sync + 'static,
    {
        self.turn_datetime = Some(Arc::new(provider));
    }

    /// The full `Config` the agent was constructed from, when available. Sourced
    /// from `provider_switch_config` - the single canonical config snapshot the
    /// agent already carries for provider-alias resolution. `None` only on
    /// configless (test-builder) agents; every production construction path
    /// (`from_config` / `from_config_with_tui_env`) populates it. Used by the
    /// vision route to resolve the configured `vision_model_provider`'s
    /// alias-specific options (the `vision` override, endpoint URI, credentials).
    fn full_config(&self) -> Option<&zeroclaw_config::schema::Config> {
        self.provider_switch_config
            .as_ref()
            .and_then(|cfg| cfg.config.as_deref())
    }

    fn turn_pacing(&self) -> zeroclaw_config::schema::PacingConfig {
        self.provider_switch_config
            .as_ref()
            .and_then(|config| config.live_config.as_ref())
            .map(|config| config.read().pacing.clone())
            .or_else(|| self.full_config().map(|config| config.pacing.clone()))
            .unwrap_or_else(|| zeroclaw_config::schema::PacingConfig {
                loop_detection_enabled: false,
                ..zeroclaw_config::schema::PacingConfig::default()
            })
    }

    fn tool_loop_cost_tracking_context(&self) -> crate::agent::loop_::ToolLoopCostTrackingContext {
        if let Ok(Some(context)) =
            crate::agent::loop_::TOOL_LOOP_COST_TRACKING_CONTEXT.try_with(Clone::clone)
        {
            return context;
        }

        crate::agent::loop_::ToolLoopCostTrackingContext::usage_only()
    }

    fn current_turn_datetime(&self) -> chrono::DateTime<chrono::Local> {
        #[cfg(any(test, feature = "test-util"))]
        if let Some(provider) = &self.turn_datetime {
            return provider();
        }

        chrono::Local::now()
    }

    /// Prefixes a user message with the current date/time in the labeled
    /// shape both embedded Agent turn paths store in history, including the
    /// streamed path used by RPC and ACP. `prompt::timestamp_user_message`
    /// owns that shape.
    fn enrich_user_message(&self, user_message: &str) -> String {
        crate::agent::prompt::timestamp_user_message(&self.current_turn_datetime(), user_message)
    }

    pub fn set_channel_name(&mut self, name: String) {
        self.channel_name = name;
    }

    /// Set the host-resolved, descriptive interaction context for this live
    /// session. This does not alter tools, policy, routing, memory, or storage.
    pub fn set_interaction_context(&mut self, interaction: Option<InteractionContext>) {
        self.interaction_context = interaction;
        self.refresh_system_prompt();
    }

    fn new_turn_id() -> String {
        uuid::Uuid::new_v4().to_string()
    }

    fn observer_agent_alias(&self) -> Option<String> {
        if self.agent_alias.is_empty() {
            None
        } else {
            Some(self.agent_alias.clone())
        }
    }

    pub fn history(&self) -> &[ConversationMessage] {
        &self.history
    }

    /// Return the owner-maintained structured history for native persistence.
    /// The Agent history is already replayed from the provider buffer with
    /// positional memory provenance applied; callers must not reconstruct it
    /// from flat wire messages or infer tool pairs from text.
    #[doc(hidden)]
    pub fn retained_context_snapshot(&self) -> zeroclaw_api::agent::RetainedContextSnapshot {
        zeroclaw_api::agent::RetainedContextSnapshot {
            retained_messages: self
                .history
                .iter()
                .filter(|message| {
                    !matches!(
                        message,
                        ConversationMessage::Chat(chat) if chat.role == "system"
                    )
                })
                .map(|message| match message {
                    ConversationMessage::AssistantToolCalls {
                        text,
                        tool_calls,
                        reasoning_content: _,
                    } => ConversationMessage::AssistantToolCalls {
                        text: text.clone(),
                        tool_calls: tool_calls.clone(),
                        reasoning_content: None,
                    },
                    other => other.clone(),
                })
                .collect(),
            breadcrumb: self.history_has_trim_breadcrumb,
        }
    }

    /// Remove the trailing assistant interruption marker
    /// (`turn-interrupted-by-user`) the tool loop appends to live history when a
    /// turn is cancelled, returning whether one was removed. When cancellation
    /// folds the marker into a partial assistant response, preserve the partial
    /// response and remove only the runtime-owned marker suffix.
    ///
    /// External surfaces that project cancellation differently on their durable
    /// transcript (the ACP channel records a structured, replay-only cancellation
    /// event instead) call this so the generic marker is not re-sent to the
    /// provider on the next turn of the same still-active session. The marker
    /// string stays owned by the runtime here rather than being re-derived and
    /// content-matched at the call site.
    pub fn strip_trailing_interruption_marker(&mut self) -> bool {
        Self::strip_interruption_marker_from(&mut self.history)
    }

    #[doc(hidden)]
    pub fn strip_interruption_marker_from(history: &mut Vec<ConversationMessage>) -> bool {
        let marker = crate::i18n::get_required_cli_string("turn-interrupted-by-user");
        let is_marker = matches!(
            history.last(),
            Some(ConversationMessage::Chat(message))
                if message.role == "assistant" && message.content == marker
        );
        if is_marker {
            history.pop();
            return true;
        }

        let folded_suffix = format!("\n\n{marker}");
        let Some(ConversationMessage::Chat(message)) = history.last_mut() else {
            return false;
        };
        if message.role != "assistant" || !message.content.ends_with(&folded_suffix) {
            return false;
        }

        message
            .content
            .truncate(message.content.len() - folded_suffix.len());
        true
    }

    /// Degrade image references in the trailing turn of live history.
    ///
    /// A turn that just ended in a non-retryable failure is the newest whole
    /// turn: its opening user prompt is the last turn-opening user message and
    /// nothing was appended after the failure. Prompt-mode `[Tool results]`
    /// carriers inside the turn are not turn openings, so the span reaches
    /// back past them to the prompt that actually opened the turn. Any
    /// attachment in that span was already rejected (or already defeated the
    /// request), so leaving it in place resends it on the next prompt of the
    /// same still-active session and reproduces the failure. The span is
    /// projected in place with the shared failed-turn media degradation (see
    /// `media_degrade::degrade_media_in_messages`); the durable transcript
    /// keeps the original content for client replay.
    ///
    /// Returns the number of image references degraded.
    pub fn degrade_trailing_turn_media(&mut self) -> usize {
        let Some(start) = self
            .history
            .iter()
            .rposition(crate::agent::turn::media_degrade::is_turn_opening_user_message)
        else {
            return 0;
        };
        crate::agent::turn::media_degrade::degrade_media_in_messages(&mut self.history[start..])
    }

    /// Replace one completed turn only after confirming that the live history
    /// still ends with the exact messages the turn committed. A mismatch is a
    /// fail-closed signal: callers must discard this Agent rather than mixing
    /// generations in its provider history.
    pub fn replace_history_suffix(
        &mut self,
        expected_suffix: &[ConversationMessage],
        replacement: Vec<ConversationMessage>,
    ) -> bool {
        if expected_suffix.is_empty() || self.history.len() < expected_suffix.len() {
            return false;
        }
        let start = self.history.len() - expected_suffix.len();
        if !self.history[start..]
            .iter()
            .zip(expected_suffix)
            .all(|(live, expected)| Self::conversation_messages_equal(live, expected))
        {
            return false;
        }
        self.history.truncate(start);
        self.history.extend(replacement);
        true
    }

    fn conversation_messages_equal(
        left: &ConversationMessage,
        right: &ConversationMessage,
    ) -> bool {
        match (left, right) {
            (ConversationMessage::Chat(left), ConversationMessage::Chat(right)) => {
                left.role == right.role && left.content == right.content
            }
            (
                ConversationMessage::AssistantToolCalls {
                    text: left_text,
                    tool_calls: left_calls,
                    reasoning_content: left_reasoning,
                },
                ConversationMessage::AssistantToolCalls {
                    text: right_text,
                    tool_calls: right_calls,
                    reasoning_content: right_reasoning,
                },
            ) => {
                left_text == right_text
                    && left_reasoning == right_reasoning
                    && left_calls.len() == right_calls.len()
                    && left_calls.iter().zip(right_calls).all(|(left, right)| {
                        left.id == right.id
                            && left.name == right.name
                            && left.arguments == right.arguments
                            && left.extra_content == right.extra_content
                    })
            }
            (
                ConversationMessage::ToolResults(left_results),
                ConversationMessage::ToolResults(right_results),
            ) => {
                left_results.len() == right_results.len()
                    && left_results.iter().zip(right_results).all(|(left, right)| {
                        left.tool_call_id == right.tool_call_id
                            && left.content == right.content
                            && left.tool_name == right.tool_name
                    })
            }
            _ => false,
        }
    }

    pub fn channel_handles(&self) -> &AgentChannelHandles {
        &self.channel_handles
    }

    pub fn populate_channels(
        &self,
        channel_map: &std::collections::HashMap<String, Arc<dyn zeroclaw_api::channel::Channel>>,
    ) -> Vec<String> {
        let mut names = Vec::new();
        for (name, ch) in channel_map {
            self.channel_handles.register_channel(name, Arc::clone(ch));
            names.push(name.clone());
        }
        names
    }

    /// Attribution fields for opening a turn span at external call sites
    /// (ACP, gateway WS) so every record inside a streamed turn carries the
    /// same `agent_alias`/`model_provider`/`model` the RPC dispatch path sets.
    /// Returns `(agent_alias, model_provider, model)`.
    pub fn attribution_fields(&self) -> (String, String, String) {
        (
            self.agent_alias.clone(),
            self.model_provider_name.clone(),
            self.model_name.clone(),
        )
    }

    /// Capacity and proactive-trim budget for the currently selected route.
    /// This is resolved on demand so a model/provider switch cannot leave a
    /// stale snapshot in a long-lived session.
    pub fn context_limits(&self) -> zeroclaw_config::schema::ResolvedContextLimits {
        self.context_limits_for_route(&self.model_provider_name, &self.model_name)
    }

    /// Build a limits resolver bound to a config generation CELL. Kept next to
    /// `sync_config_generation` because the two form the single-generation
    /// contract: this resolver reports capacity/budget from whatever generation
    /// that function last published, which is the same generation
    /// `try_apply_model_switch` rebuilds the provider and route resolver from.
    pub fn context_generation_limits_resolver(
        generation: ConfigGeneration,
        agent_alias: String,
    ) -> impl Fn(&str, &str) -> zeroclaw_config::schema::ResolvedContextLimits + Send + Sync + 'static
    {
        move |provider_ref, model| {
            let config = Arc::clone(&generation.read());
            config.resolved_context_limits_for_route(&agent_alias, provider_ref, model)
        }
    }

    /// Republish the agent's config generation from its acknowledged live model
    /// config source, when one exists.
    ///
    /// Called at a turn boundary, before any route is resolved. Provider
    /// rebuilding (`try_apply_model_switch`, via `provider_switch_config`) and
    /// limit resolution (`context_limits_for_route`, via `config_generation`)
    /// then read one identical `Arc<Config>`, so dispatch, route identity, and
    /// reported limits cannot straddle a mid-session `config/set`. Within a turn
    /// the generation is stable. Direct ACP/WS agents intentionally have no
    /// live model source here: they remain wholly on their construction
    /// generation until reconnect instead of partially adopting a reload.
    pub fn sync_config_generation(&mut self) {
        let Some(live) = self
            .provider_switch_config
            .as_ref()
            .and_then(|cfg| cfg.live.as_ref())
            .cloned()
        else {
            return;
        };
        let latest = Arc::new(live.read().clone());
        if let Some(generation) = self.config_generation.as_ref() {
            *generation.write() = Arc::clone(&latest);
        }
        if let Some(switch_config) = self.provider_switch_config.as_mut() {
            switch_config.config = Some(latest);
        }
    }

    /// Resolve capacity and proactive budget for a route selected for the
    /// current turn, including values supplied by a live-config resolver.
    pub fn context_limits_for_route(
        &self,
        provider_name: &str,
        model: &str,
    ) -> zeroclaw_config::schema::ResolvedContextLimits {
        self.context_limits_resolver.as_ref().map_or_else(
            || self.config.resolved.context_limits(),
            |resolve| resolve(provider_name, model),
        )
    }

    /// Re-read the workspace personality files (`AGENTS.md`, `SOUL.md`, ...)
    /// and rebuild the system prompt from them. A session otherwise keeps the
    /// text it captured on its first build, so edits reach new sessions only.
    /// Returns whether the rendered text replaced a different one; a change
    /// alters the system prompt, which heads the cached prefix, so the next
    /// request may reuse less of the provider's cache. Read or rebuild errors,
    /// or losing every previously loaded file, keep the prior context intact.
    pub fn reload_personality(&mut self) -> Result<bool> {
        let fresh = crate::agent::prompt::render_identity_snapshot(
            Some(&self.identity_config),
            &self.agent_workspace_dir,
            self.inject_memory,
        )?;
        if fresh.files.is_empty()
            && self
                .identity_snapshot
                .get()
                .is_some_and(|previous| !previous.files.is_empty())
        {
            anyhow::bail!("No personality files loaded; keeping the previous context");
        }
        if fresh.is_empty() {
            if self.identity_snapshot.get().is_some() {
                anyhow::bail!("No identity content loaded; keeping the previous context");
            }
            // A valid AIEOS-only identity can be cached, but an empty render
            // during a temporary gap must be retried on the next build.
            return Ok(false);
        }
        // An empty initial render is not pinned, but its system message is
        // still the context being replaced when files become available.
        // Reuse that message as the evidence of a prior build.
        let changed = self.identity_snapshot.get().map_or_else(
            || {
                matches!(
                    self.history.first(),
                    Some(ConversationMessage::Chat(message)) if message.role == "system"
                )
            },
            |previous| previous.text != fresh.text,
        );
        let previous = self.identity_snapshot.take();
        let _ = self.identity_snapshot.set(fresh);
        if changed {
            let dispatcher = tool_dispatcher_for_provider(
                &self.config,
                self.model_provider.as_ref(),
                &self.model_name,
            );
            if let Err(error) = self.rebuild_system_prompt_for_dispatcher(dispatcher.as_ref()) {
                // Rebuild only mutates history after successful prompt assembly.
                // Restore the matching snapshot before reporting a failed reload.
                let _ = self.identity_snapshot.take();
                if let Some(previous) = previous {
                    let _ = self.identity_snapshot.set(previous);
                }
                return Err(error);
            }
        }
        Ok(changed)
    }

    pub fn clear_history(&mut self) {
        self.history.clear();
        self.history_has_trim_breadcrumb = false;
    }

    pub fn set_history_has_trim_breadcrumb(&mut self, flag: bool) {
        self.history_has_trim_breadcrumb = flag;
    }

    pub fn history_has_trim_breadcrumb(&self) -> bool {
        self.history_has_trim_breadcrumb
    }

    pub fn history_trim_generation(&self) -> u64 {
        self.history_trim_generation
    }

    fn encode_response_cache_transcript(messages: &[ChatMessage]) -> String {
        let mut transcript = String::new();
        for message in messages {
            transcript.push_str("role=");
            transcript.push_str(&message.role.len().to_string());
            transcript.push(':');
            transcript.push_str(&message.role);
            transcript.push_str(";content=");
            transcript.push_str(&message.content.len().to_string());
            transcript.push(':');
            transcript.push_str(&message.content);
            transcript.push('\n');
        }
        transcript
    }

    fn memory_injection_active(&self) -> bool {
        if self.memory.name() == "none" {
            return false;
        }
        matches!(
            crate::agent::memory_inject::resolve_inject_policy(
                zeroclaw_api::ingress::TurnOrigin::AgentDirect,
                self.memory_session_id.is_some(),
                false,
            ),
            crate::agent::memory_inject::InjectPolicy::Inject { .. }
        )
    }

    fn response_cache_key_for_messages(
        &self,
        messages: &[ChatMessage],
        effective_model: &str,
        routed_provider: Option<(&str, &dyn ModelProvider)>,
    ) -> Option<String> {
        // Bypass the cache when a per-turn memory preamble the key cannot see
        // will be injected downstream (see `memory_injection_active`), or when
        // hooks/tools can change the final provider request after this point.
        let (provider_name, provider) = routed_provider.unwrap_or((
            self.model_provider_name.as_str(),
            self.model_provider.as_ref(),
        ));
        if self.temperature != Some(0.0)
            || self.response_cache.is_none()
            || self.memory_injection_active()
            || zeroclaw_api::NATIVE_THINKING_OVERRIDE
                .try_with(Option::is_some)
                .unwrap_or(false)
            || self
                .hook_runner
                .as_ref()
                .is_some_and(|runner| !runner.is_empty())
            || !self.tools.is_empty()
            || self.activated_tools.is_some()
            || !provider.has_stable_request_identity(effective_model)
        {
            return None;
        }

        if messages
            .iter()
            .filter(|message| message.role != "system")
            .any(|message| message.content.contains("[IMAGE:"))
        {
            return None;
        }

        let transcript = Self::encode_response_cache_transcript(messages);
        let provider_model_identity = format!(
            "provider={}:{};alias={}:{};model={}:{}",
            provider_name.len(),
            provider_name,
            provider.alias().len(),
            provider.alias(),
            effective_model.len(),
            effective_model,
        );

        Some(zeroclaw_memory::response_cache::ResponseCache::cache_key(
            &provider_model_identity,
            None,
            &transcript,
        ))
    }

    async fn append_streamed_user_message_to_history(
        &mut self,
        user_message: &str,
        new_msgs: &mut Vec<ConversationMessage>,
        turn_id: &str,
    ) {
        // Memory context is injected once in the engine, keyed on the
        // ingress origin (agent::memory_inject).
        if self.auto_save {
            let store_start = std::time::Instant::now();
            let store_result = self
                .memory
                .store(
                    "user_msg",
                    user_message,
                    MemoryCategory::Conversation,
                    self.memory_session_id.as_deref(),
                )
                .await;
            self.observer.record_event(&ObserverEvent::MemoryStore {
                category: MemoryCategory::Conversation.to_string(),
                backend: self.memory.name().to_string(),
                duration: store_start.elapsed(),
                success: store_result.is_ok(),
                channel: Some(self.channel_name.clone()),
                agent_alias: self.observer_agent_alias(),
                turn_id: Some(turn_id.to_string()),
            });
        }

        let enriched = self.enrich_user_message(user_message);

        let user_msg = ConversationMessage::Chat(ChatMessage::user(enriched));
        new_msgs.push(user_msg.clone());
        self.history.push(user_msg);
    }

    pub fn set_memory_session_id(&mut self, session_id: Option<String>) {
        self.memory_session_id = session_id;
    }

    pub fn set_temperature(&mut self, temperature: Option<f64>) {
        self.temperature = temperature;
    }

    pub fn refresh_memory_embedder(
        &self,
        model_provider: &str,
        api_key: Option<&str>,
        model: &str,
        dimensions: usize,
    ) {
        self.memory
            .refresh_embedder(model_provider, api_key, model, dimensions);
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn temperature_for_test(&self) -> Option<f64> {
        self.temperature
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn multimodal_config_for_test(&self) -> &zeroclaw_config::schema::MultimodalConfig {
        &self.multimodal_config
    }

    pub fn set_model_name(&mut self, model_name: String) {
        self.model_name = model_name;
    }

    /// Mark the current model/provider selection as an explicit runtime choice.
    pub fn disable_automatic_model_routing(&mut self) {
        self.automatic_model_routing = false;
    }

    pub fn set_model_provider(&mut self, model_provider: Box<dyn ModelProvider>) {
        self.model_provider = model_provider;
    }

    pub fn set_model_provider_name(&mut self, model_provider_name: String) {
        self.model_provider_name = model_provider_name;
    }

    /// Refreshes the `[multimodal]` policy snapshot alongside a live provider
    /// swap. The provider boundary carries its own clone of the same policy,
    /// so both must move together or the runtime preparation pass and the
    /// provider boundary disagree after a refresh.
    pub fn set_multimodal_config(&mut self, config: zeroclaw_config::schema::MultimodalConfig) {
        self.multimodal_config = config;
    }

    /// Install the route resolver that belongs to a newly swapped provider.
    /// The resolver holds the hint→provider/model route table bound to a
    /// specific provider set, so it MUST be replaced together with the provider
    /// box (see `set_model_provider`); otherwise a routed hint resolves through
    /// the previous provider's table while the new provider serves the call.
    pub fn set_model_route_resolver(
        &mut self,
        model_route_resolver: Arc<zeroclaw_providers::router::ModelRouteResolver>,
    ) {
        self.model_route_resolver = model_route_resolver;
    }

    /// Publish the config generation a freshly swapped provider box was built
    /// from. MUST be called in the same state transition as
    /// `set_model_provider` / `set_model_route_resolver` (see
    /// `SessionStore::apply_model_provider`): it moves the provider-rebuild
    /// snapshot and the limits generation together, so a later explicit
    /// `model_switch` cannot rebuild dispatch from stale profiles and routes
    /// while `context_limits_for_route` reports the new config's capacity.
    pub fn set_config_generation(
        &mut self,
        config_generation: Arc<zeroclaw_config::schema::Config>,
    ) {
        if let Some(generation) = self.config_generation.as_ref() {
            *generation.write() = Arc::clone(&config_generation);
        }
        match self.provider_switch_config.as_mut() {
            Some(switch_config) => {
                switch_config.config = Some(config_generation);
            }
            None => {
                self.provider_switch_config = Some(ProviderSwitchConfig {
                    config: Some(config_generation),
                    live_config: None,
                    live: None,
                });
            }
        }
    }

    /// Resolve a selector through the agent's CURRENT route resolver. Test-only
    /// accessor so cross-module tests (e.g. RPC session refresh) can assert the
    /// resolver was replaced together with the provider box.
    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn resolved_route_for_test(
        &self,
        selector: &str,
    ) -> zeroclaw_providers::router::ResolvedModelRoute {
        self.model_route_resolver.resolve(selector)
    }

    pub fn set_tool_dispatcher(&mut self, tool_dispatcher: Box<dyn ToolDispatcher>) {
        self.tool_dispatcher = tool_dispatcher;
        self.refresh_system_prompt();
    }

    fn refresh_system_prompt(&mut self) {
        let Some(ConversationMessage::Chat(first)) = self.history.first() else {
            return;
        };
        if first.role != "system" {
            return;
        }
        if let Ok(sys) = self.build_system_prompt() {
            self.history[0] = ConversationMessage::Chat(ChatMessage::system(sys));
        }
    }

    /// Pin this session's memory to its OWNER's private plane (RFC 7141).
    ///
    /// Called once at session construction with the session owner's scope,
    /// never with a later caller's: an administrator prompting another
    /// principal's session must not re-route that session's memory. Afterwards
    /// the agent's own memory and the runtime's native memory tools use the
    /// backend's principal-scoped forms; a backend without private support
    /// fails them closed. Tools a [`ToolSource`](crate::composition::ToolSource)
    /// supplied keep the memory handle they were built with, so in a
    /// supplied-only registry routing changes only the agent's own memory.
    /// The shared operator (no owner) keeps the legacy shared handle.
    ///
    /// Idempotent: a second call with the same owner is a no-op, and a call
    /// with a different owner is refused. Routing after a native memory tool
    /// has run is refused and leaves the agent unchanged. A registry that
    /// cannot carry the owner (a memory-starting tool and no session route),
    /// or a delegate already bound to another owner, is refused and leaves the
    /// agent unchanged.
    pub fn route_memory_to_principal(
        &mut self,
        scope: zeroclaw_api::memory_traits::PrincipalScope,
    ) -> anyhow::Result<()> {
        if let Some(current) = &self.memory_principal {
            if *current == scope {
                return Ok(());
            }
            anyhow::bail!(
                "session memory is already pinned to principal {:?}; refusing to re-route it",
                current.principal_id
            );
        }
        if self.delegate_tool.is_none()
            && self
                .tools
                .iter()
                .any(|tool| tool.name() == crate::tools::DelegateTool::NAME)
        {
            anyhow::bail!("owned session has a delegate tool without a principal binding handle");
        }
        let routed: Arc<dyn Memory> = Arc::new(zeroclaw_memory::PrincipalPlaneMemory::new(
            Arc::clone(&self.memory),
            scope.clone(),
        ));
        // Tools that start memory work of their own (a pipeline's memory steps,
        // a subagent's child run, the SOP tools' audit) follow the session
        // through a shared route. Refuse before anything moves when the
        // registry cannot carry the owner or its route holds another plane.
        self.tools.check_session_memory_pin(&routed)?;
        // The delegate carries the owner into the runs it starts. Refuse
        // before anything binds when it already carries another owner.
        if let Some(delegate) = &self.delegate_tool {
            delegate.check_principal_scope(&scope)?;
        }
        self.tools
            .rebind_memory_tools(&self.memory, Arc::clone(&routed), &self.memory_security)?;
        // Pin the route and bind the delegate only after the native binding
        // accepted `routed`, so a routing the memory binding refuses leaves
        // both unbound. The checks above and `&mut self` mean nothing pinned
        // the route or bound the delegate to another owner since.
        self.tools
            .pin_session_memory(Arc::clone(&routed), Arc::clone(&self.memory_security))?;
        if let Some(delegate) = &self.delegate_tool {
            delegate.bind_principal_scope(scope.clone())?;
        }
        // Commit only after every genuine capture's shared owner accepted its
        // one-time binding. A used/foreign owner leaves the Agent unchanged.
        self.memory = routed;
        self.memory_principal = Some(scope);
        Ok(())
    }

    /// The principal whose private plane this session's memory is pinned to,
    /// if any.
    pub fn memory_principal(&self) -> Option<&str> {
        self.memory_principal
            .as_ref()
            .map(|scope| scope.principal_id.as_str())
    }

    /// Apply a current principal tool ceiling to an existing session. This is
    /// intentionally narrowing-only: session construction already intersects
    /// the principal and agent policies, while a later policy refresh must
    /// never let an old static or activated tool survive a removed grant.
    ///
    /// Pinned MCP resource content is governed by the same selector: each
    /// block was admitted at assembly under its `<server>__<uri>` name, so a
    /// narrowing that no longer names it withdraws the block from every later
    /// prompt rather than letting construction-time text outlive its grant.
    pub fn narrow_to_principal_tools(&mut self, allowed: Option<&[String]>) {
        let Some(allowed) = allowed else {
            return;
        };
        self.tools
            .retain(|tool| allowed.iter().any(|name| name == tool.name()));
        if let Some(search) = &self.tool_search {
            search.narrow_to_caller(allowed);
        }
        if let Some(activated) = &self.activated_tools {
            // A poisoned lock must not preserve a revoked executable tool.
            activated
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain_allowed(allowed);
        }
        self.mcp_pinned.retain(|block| allowed.contains(&block.key));
        self.disable_principal_unaware_nested_tools();
    }

    /// Apply fresh principal grants through the same monotonic tool posture
    /// for prompt admission and steering, including its post-write recheck.
    #[doc(hidden)]
    pub fn apply_principal_tool_posture(&mut self, posture: crate::agent::SteeringPosture) {
        self.narrow_to_principal_tools(posture.tool_ceiling.as_deref());
        if posture.disable_principal_unaware_nested_tools {
            self.disable_principal_unaware_nested_tools();
        }
        if posture.withhold_unrestricted_tools {
            self.withhold_unrestricted_tools();
        }
    }

    /// The owner a cross-agent SOP step of this session re-assembles under:
    /// `Some(None)` for an unowned session, `Some(Some(scope))` for an owned
    /// one, whose step agent then runs on the owner's plane for that agent.
    /// `None` refuses the step: the session is owned but its memory handle
    /// does not report the scope it is pinned to, so the owner cannot be
    /// carried into the step.
    fn sop_step_memory_owner(&self) -> Option<Option<zeroclaw_api::memory_traits::PrincipalScope>> {
        let scope = self.memory.principal_scope();
        if self.memory_principal.is_some() && scope.is_none() {
            return None;
        }
        Some(scope)
    }

    /// Judge one steering message's sender now. A refused message is logged
    /// and must be dropped. An admitted one applies its sender's current tool
    /// posture at once, so the round it steers runs with no more than that
    /// sender holds; narrowing only removes tools, so a later re-check that
    /// applies it again is harmless.
    fn admit_steering_input(&mut self, input: &crate::agent::SteeringInput, turn_id: &str) -> bool {
        match input.admit() {
            crate::agent::SteeringAdmission::Refused(reason) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_category(::zeroclaw_log::EventCategory::Agent)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "turn_id": turn_id,
                            "reason": reason,
                        })),
                    "steering message dropped: its sender may no longer steer this turn"
                );
                false
            }
            crate::agent::SteeringAdmission::Admitted(posture) => {
                self.apply_principal_tool_posture(posture);
                true
            }
        }
    }

    /// Take every pending steering message through its memory write and
    /// enrichment, in arrival order. Each message is judged immediately
    /// before its own write, not when its batch was drained: an earlier
    /// message's write can yield, and a sender revoked meanwhile must not
    /// reach memory or the model. Messages that arrive during those writes
    /// are taken in the same pass. The results keep their checks, because the
    /// caller must judge them once more after the last write
    /// ([`Self::readmit_prepared_steering`]).
    async fn prepare_steering(
        &mut self,
        steering_rx: &mut Option<&mut tokio::sync::mpsc::Receiver<crate::agent::SteeringInput>>,
        turn_id: &str,
    ) -> Vec<(crate::agent::SteeringInput, ChatMessage)> {
        let mut prepared = Vec::new();
        loop {
            let batch = crate::agent::loop_::drain_steering_messages(steering_rx);
            if batch.is_empty() {
                return prepared;
            }
            for input in batch {
                match steering_policy(input.text(), input.ingress(), &IngressPolicy::default()) {
                    IngressDecision::Drop { .. } => continue,
                    IngressDecision::Loop | IngressDecision::Annotate { .. } => {}
                    IngressDecision::Gate { .. } => {
                        // SOP diversion is not wired yet; preserve Loop behavior.
                    }
                }
                if !self.admit_steering_input(&input, turn_id) {
                    continue;
                }
                // Mirror the enrichment logic from append_streamed_user_message_to_history
                // but route through the round's messages instead of self.history/new_msgs.
                if self.auto_save {
                    let store_start = std::time::Instant::now();
                    let store_result = self
                        .memory
                        .store(
                            "user_msg",
                            input.text(),
                            MemoryCategory::Conversation,
                            self.memory_session_id.as_deref(),
                        )
                        .await;
                    self.observer.record_event(&ObserverEvent::MemoryStore {
                        category: MemoryCategory::Conversation.to_string(),
                        backend: self.memory.name().to_string(),
                        duration: store_start.elapsed(),
                        success: store_result.is_ok(),
                        channel: Some(self.channel_name.clone()),
                        agent_alias: self.observer_agent_alias(),
                        turn_id: Some(turn_id.to_string()),
                    });
                }
                let enriched = self.enrich_user_message(input.text());
                prepared.push((input, ChatMessage::user(enriched)));
            }
        }
    }

    /// Judge prepared steering once more, after every write
    /// [`Self::prepare_steering`] awaited, and return the messages whose
    /// senders may still steer. The caller consumes them with no await in
    /// between, so this is the check the steered round runs under.
    fn readmit_prepared_steering(
        &mut self,
        prepared: Vec<(crate::agent::SteeringInput, ChatMessage)>,
        turn_id: &str,
    ) -> Vec<ChatMessage> {
        let mut admitted = Vec::with_capacity(prepared.len());
        for (input, message) in prepared {
            if self.admit_steering_input(&input, turn_id) {
                admitted.push(message);
            }
        }
        admitted
    }

    /// Nested builders do not yet carry the RPC principal's two selectors.
    /// Refuse only those entry points, not the correctly narrowed parent turn.
    pub(crate) fn disable_principal_unaware_nested_tools(&mut self) {
        self.tools
            .retain(|tool| !tool.requires_unrestricted_principal());
        self.refresh_system_prompt();
    }

    /// Bind the retained delegate's child registries to the originating RPC
    /// credential's live authority, so a child built after that credential
    /// loses administrator authority withholds what this Agent withholds.
    #[doc(hidden)]
    pub fn bind_principal_admission(&self, admission: Arc<dyn Fn() -> bool + Send + Sync>) {
        if let Some(delegate) = &self.delegate_tool {
            delegate.set_principal_admission(admission);
        }
    }

    /// A tool that requires an unrestricted principal does work the caller's
    /// principal does not carry: it starts headless or scheduled runs, turns
    /// on other agents, SOP steps, or reads and writes other principals'
    /// sessions. A principal without operator reach holds none of them,
    /// whatever its selectors admit. Skill aliases forward the marker and go
    /// too. The delegate stays when this Agent holds its handle: the handle
    /// makes every registry it builds withhold them as well. Like the
    /// selector narrowing, this never restores a tool.
    pub(crate) fn withhold_unrestricted_tools(&mut self) {
        let delegate_withholds = match &self.delegate_tool {
            Some(delegate) => {
                delegate.withhold_unrestricted_tools();
                true
            }
            None => false,
        };
        let held = self.tools.len();
        self.tools.retain(|tool| {
            (delegate_withholds && tool.name() == crate::tools::DelegateTool::NAME)
                || !tool.requires_unrestricted_principal()
        });
        // This runs at prompt and steering admission; rebuild only when the
        // tool set it lists actually changed.
        if self.tools.len() != held {
            self.refresh_system_prompt();
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn tools_for_test(&self) -> &[Box<dyn Tool>] {
        &self.tools
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn set_history_for_test(&mut self, history: Vec<ConversationMessage>) {
        self.history = history;
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn build_system_prompt_with_dispatcher_for_test(
        &self,
        dispatcher: &dyn ToolDispatcher,
    ) -> Result<String> {
        self.build_system_prompt_with_dispatcher(dispatcher)
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn rebuild_streamed_system_prompt_for_active_provider_for_test(
        &mut self,
        loop_history: &mut [ChatMessage],
    ) -> Result<()> {
        self.rebuild_streamed_system_prompt_for_active_provider(loop_history)
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn tool_names(&self) -> Vec<&str> {
        self.tools.iter().map(|t| t.name()).collect()
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn unrestricted_tool_names_for_test(&self) -> Vec<&str> {
        self.tools
            .iter()
            .filter(|t| t.requires_unrestricted_principal())
            .map(|t| t.name())
            .collect()
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn set_auto_save_memory_for_test(&mut self, memory: Arc<dyn Memory>) {
        self.memory = memory;
        self.auto_save = true;
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn system_prompt_for_test(&self) -> Result<String> {
        self.build_system_prompt()
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub async fn dispatch_tool_for_test(
        &self,
        name: &str,
        args: serde_json::Value,
    ) -> super::tool_execution::ToolExecutionOutcome {
        super::tool_execution::execute_one_tool(
            name,
            args,
            Some("principal-test-call"),
            super::tool_execution::ToolDispatchContext {
                tools_registry: &self.tools,
                activated_tools: self.activated_tools.as_ref(),
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
            },
            &super::turn::TurnMeta {
                agent_alias: Some(&self.agent_alias),
                parent_agent_alias: None,
                turn_id: "principal-test-turn",
                channel_name: "rpc",
            },
            self.observer.as_ref(),
            None,
            None,
            None,
        )
        .await
        .expect("production dispatch returns a tool outcome")
    }

    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub async fn execute_tool_for_test(
        &self,
        name: &str,
        args: serde_json::Value,
    ) -> Option<anyhow::Result<zeroclaw_api::tool::ToolResult>> {
        let tool = crate::agent::tool_execution::find_tool(&self.tools, name)?;
        Some(tool.execute(args).await)
    }

    pub fn seed_history(&mut self, messages: &[ChatMessage]) {
        let _ = self.seed_history_with_event(messages);
    }

    /// Hydrate prior chat messages and return a transport event when restoring
    /// the history enforces the structured whole-turn limit.
    pub fn seed_history_with_event(&mut self, messages: &[ChatMessage]) -> Option<TurnEvent> {
        if self.history.is_empty()
            && let Ok(sys) = self.build_system_prompt()
        {
            self.history
                .push(ConversationMessage::Chat(ChatMessage::system(sys)));
        }
        for msg in messages {
            if msg.role != "system" {
                self.history.push(ConversationMessage::Chat(msg.clone()));
            }
        }
        self.trim_history(None)
            .map(HistoryTrimNotice::into_turn_event)
    }

    /// Hydrate the agent with a full `ConversationMessage` history (e.g. restored
    /// from an ACP session store). Preserves all variants including `AssistantToolCalls`
    /// and `ToolResults` — use this for ACP restore; use `seed_history` for flat
    /// channel session hydration.
    pub fn seed_conversation_history(&mut self, messages: Vec<ConversationMessage>) {
        let _ = self.seed_conversation_history_with_event(messages);
    }

    /// Hydrate structured conversation history and return a transport event
    /// when restoring the history enforces the structured whole-turn limit.
    pub fn seed_conversation_history_with_event(
        &mut self,
        messages: Vec<ConversationMessage>,
    ) -> Option<TurnEvent> {
        if self.history.is_empty()
            && let Ok(sys) = self.build_system_prompt()
        {
            self.history
                .push(ConversationMessage::Chat(ChatMessage::system(sys)));
        }
        for msg in messages {
            // Skip system messages from the seed — the system prompt is already prepended above.
            if matches!(&msg, ConversationMessage::Chat(m) if m.role == "system") {
                continue;
            }
            self.history.push(msg);
        }
        // Trim immediately so pre_len snapshots (taken before the first turn)
        // are always within the configured limit; otherwise a long restored
        // history would cause history[pre_len..] to panic after trim_history
        // shrinks the vec below pre_len during the turn.
        self.trim_history(None)
            .map(HistoryTrimNotice::into_turn_event)
    }

    pub async fn from_config(config: &Config, agent_alias: &str) -> Result<Self> {
        Self::from_config_with_session_cwd(config, agent_alias, None).await
    }

    pub async fn from_config_with_session_cwd(
        config: &Config,
        agent_alias: &str,
        session_cwd: Option<&Path>,
    ) -> Result<Self> {
        Self::from_config_with_session_cwd_and_mcp(config, agent_alias, session_cwd, true).await
    }

    pub async fn from_config_with_session_cwd_and_mcp(
        config: &Config,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
    ) -> Result<Self> {
        Self::from_config_with_session_cwd_and_mcp_approval_mode(
            config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            false,
            false,
            // Non-ACP construction path: `deliver_file` has no transport here.
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            CapabilityBinding::ConfigBacked,
        )
        .await
    }

    pub async fn from_config_with_session_cwd_and_mcp_backchannel(
        config: &Config,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        acp_delivery: bool,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        canvas_store: Option<tools::CanvasStore>,
    ) -> Result<Self> {
        Self::from_config_with_session_cwd_and_mcp_backchannel_with_capability(
            config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            exclude_memory,
            acp_delivery,
            sop_engine,
            sop_audit,
            canvas_store,
            None,
        )
        .await
    }

    pub async fn from_config_with_session_cwd_and_mcp_backchannel_with_capability(
        config: &Config,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        acp_delivery: bool,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        canvas_store: Option<tools::CanvasStore>,
        execution_capability: Option<AgentExecutionCapability>,
    ) -> Result<Self> {
        Self::from_config_with_session_cwd_and_mcp_approval_mode(
            config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            true,
            exclude_memory,
            acp_delivery,
            None,
            sop_engine,
            sop_audit,
            canvas_store,
            None,
            None,
            None,
            None,
            execution_capability,
            CapabilityBinding::ConfigBacked,
        )
        .await
    }

    pub async fn from_config_with_session_cwd_and_mcp_backchannel_and_acp_sessions(
        config: &Config,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        acp_delivery: bool,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        canvas_store: Option<tools::CanvasStore>,
        acp_session_store: Arc<zeroclaw_infra::acp_session_store::AcpSessionStore>,
    ) -> Result<Self> {
        Self::from_config_with_session_cwd_and_mcp_approval_mode(
            config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            true,
            exclude_memory,
            acp_delivery,
            None,
            sop_engine,
            sop_audit,
            canvas_store,
            Some(acp_session_store),
            None,
            None,
            None,
            None,
            CapabilityBinding::ConfigBacked,
        )
        .await
    }

    /// Build a daemon-backed ACP/WS Agent whose model route generation is pinned
    /// until reconnect while independently live tool/history policy continues
    /// to follow the shared config.
    pub async fn from_pinned_live_config_with_session_cwd_and_mcp_backchannel(
        live_config: zeroclaw_config::live::LiveConfigHandle,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        acp_delivery: bool,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        canvas_store: Option<tools::CanvasStore>,
    ) -> Result<Self> {
        Self::from_live_config_with_session_cwd_and_mcp_backchannel_with_capability(
            live_config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            exclude_memory,
            acp_delivery,
            sop_engine,
            sop_audit,
            canvas_store,
            None,
        )
        .await
    }

    pub async fn from_live_config_with_session_cwd_and_mcp_backchannel_with_capability(
        live_config: zeroclaw_config::live::LiveConfigHandle,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        acp_delivery: bool,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        canvas_store: Option<tools::CanvasStore>,
        execution_capability: Option<AgentExecutionCapability>,
    ) -> Result<Self> {
        let config = live_config.read().clone();
        Self::from_config_with_session_cwd_and_mcp_approval_mode(
            &config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            true,
            exclude_memory,
            acp_delivery,
            None,
            sop_engine,
            sop_audit,
            canvas_store,
            None,
            Some(live_config),
            None,
            None,
            execution_capability,
            CapabilityBinding::ConfigBacked,
        )
        .await
    }

    /// Build a daemon-backed ACP/WS Agent from live tool and history policy
    /// while keeping its model route generation pinned until reconnect.
    pub async fn from_live_config_with_session_cwd_and_mcp_backchannel(
        live_config: zeroclaw_config::live::LiveConfigHandle,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        acp_delivery: bool,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        canvas_store: Option<tools::CanvasStore>,
    ) -> Result<Self> {
        Self::from_pinned_live_config_with_session_cwd_and_mcp_backchannel(
            live_config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            exclude_memory,
            acp_delivery,
            sop_engine,
            sop_audit,
            canvas_store,
        )
        .await
    }

    pub async fn from_live_config_with_session_cwd_and_mcp_backchannel_and_acp_sessions(
        live_config: zeroclaw_config::live::LiveConfigHandle,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        acp_delivery: bool,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        canvas_store: Option<tools::CanvasStore>,
        acp_session_store: Arc<zeroclaw_infra::acp_session_store::AcpSessionStore>,
    ) -> Result<Self> {
        Self::from_live_config_with_session_cwd_and_mcp_backchannel_and_acp_sessions_with_capability(
            live_config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            exclude_memory,
            acp_delivery,
            sop_engine,
            sop_audit,
            canvas_store,
            acp_session_store,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn from_live_config_with_session_cwd_and_mcp_backchannel_and_acp_sessions_with_capability(
        live_config: zeroclaw_config::live::LiveConfigHandle,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        acp_delivery: bool,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        canvas_store: Option<tools::CanvasStore>,
        acp_session_store: Arc<zeroclaw_infra::acp_session_store::AcpSessionStore>,
        execution_capability: Option<AgentExecutionCapability>,
    ) -> Result<Self> {
        let config = live_config.read().clone();
        Self::from_config_with_session_cwd_and_mcp_approval_mode(
            &config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            true,
            exclude_memory,
            acp_delivery,
            None,
            sop_engine,
            sop_audit,
            canvas_store,
            Some(acp_session_store),
            Some(live_config),
            None,
            None,
            execution_capability,
            CapabilityBinding::ConfigBacked,
        )
        .await
    }

    /// Like [`Self::from_config_with_session_cwd_and_mcp_backchannel`] but also
    /// injects the TUI's captured shell environment so that tools like
    /// `ShellTool` inherit the user's real `PATH`, `SSH_AUTH_SOCK`, etc.
    /// rather than the daemon's stripped-down process environment.
    pub async fn from_config_with_tui_env(
        config: &Config,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        tui_env: Option<std::collections::HashMap<String, String>>,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
    ) -> Result<Self> {
        Self::from_config_with_tui_env_with_capability(
            config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            exclude_memory,
            tui_env,
            sop_engine,
            sop_audit,
            None,
        )
        .await
    }

    pub async fn from_config_with_tui_env_with_capability(
        config: &Config,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        tui_env: Option<std::collections::HashMap<String, String>>,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        execution_capability: Option<AgentExecutionCapability>,
    ) -> Result<Self> {
        Self::from_config_with_session_cwd_and_mcp_approval_mode(
            config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            true,
            exclude_memory,
            // TUI turns never transport an ACP file attachment.
            false,
            tui_env,
            sop_engine,
            sop_audit,
            None,
            None,
            None,
            None,
            None,
            execution_capability,
            CapabilityBinding::ConfigBacked,
        )
        .await
    }

    /// Build a daemon-backed TUI Agent whose structured-history cap follows
    /// the shared config after reloads.
    #[allow(clippy::too_many_arguments)]
    pub async fn from_live_config_with_tui_env(
        live_config: zeroclaw_config::live::LiveConfigHandle,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        tui_env: Option<std::collections::HashMap<String, String>>,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
    ) -> Result<Self> {
        Self::from_live_config_with_tui_env_and_principal_tools(
            live_config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            exclude_memory,
            tui_env,
            sop_engine,
            sop_audit,
            None,
        )
        .await
    }

    /// Additive RPC constructor. The shared resolver owns grants; this argument
    /// is only the current assembly ceiling, not a long-lived policy snapshot.
    #[allow(clippy::too_many_arguments)]
    pub async fn from_live_config_with_tui_env_and_principal_tools(
        live_config: zeroclaw_config::live::LiveConfigHandle,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        tui_env: Option<std::collections::HashMap<String, String>>,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        principal_allowed_tools: Option<Vec<String>>,
    ) -> Result<Self> {
        Self::from_live_config_bound(
            live_config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            exclude_memory,
            tui_env,
            sop_engine,
            sop_audit,
            None,
            principal_allowed_tools,
            CapabilityBinding::ConfigBacked,
        )
        .await
    }

    /// [`Agent::from_live_config_with_tui_env_and_principal_tools`] with the
    /// agent's provider, memory, observer and supplied tools taken from
    /// `capabilities`, resolving for `principal` (the RPC connection's).
    #[allow(clippy::too_many_arguments)]
    pub async fn from_live_config_with_tui_env_and_principal_tools_and_capabilities(
        live_config: zeroclaw_config::live::LiveConfigHandle,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        tui_env: Option<std::collections::HashMap<String, String>>,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        principal_allowed_tools: Option<Vec<String>>,
        capabilities: crate::composition::RuntimeCapabilities,
        principal: Option<zeroclaw_api::principal::PrincipalId>,
    ) -> Result<Self> {
        Self::from_live_config_bound(
            live_config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            exclude_memory,
            tui_env,
            sop_engine,
            sop_audit,
            None,
            principal_allowed_tools,
            CapabilityBinding::Supplied {
                capabilities,
                principal,
            },
        )
        .await
    }

    /// Build a daemon-backed ACP TUI Agent with supplied capabilities,
    /// resolving for `principal`.
    #[allow(clippy::too_many_arguments)]
    pub async fn from_live_config_with_tui_env_and_acp_sessions_and_capabilities(
        live_config: zeroclaw_config::live::LiveConfigHandle,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        tui_env: Option<std::collections::HashMap<String, String>>,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        acp_session_store: Arc<zeroclaw_infra::acp_session_store::AcpSessionStore>,
        principal_allowed_tools: Option<Vec<String>>,
        capabilities: crate::composition::RuntimeCapabilities,
        principal: Option<zeroclaw_api::principal::PrincipalId>,
    ) -> Result<Self> {
        Self::from_live_config_bound(
            live_config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            exclude_memory,
            tui_env,
            sop_engine,
            sop_audit,
            Some(acp_session_store),
            principal_allowed_tools,
            CapabilityBinding::Supplied {
                capabilities,
                principal,
            },
        )
        .await
    }

    /// The daemon-backed live-config construction both RPC constructor
    /// families share.
    #[allow(clippy::too_many_arguments)]
    async fn from_live_config_bound(
        live_config: zeroclaw_config::live::LiveConfigHandle,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        tui_env: Option<std::collections::HashMap<String, String>>,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        acp_session_store: Option<Arc<zeroclaw_infra::acp_session_store::AcpSessionStore>>,
        principal_allowed_tools: Option<Vec<String>>,
        binding: CapabilityBinding,
    ) -> Result<Self> {
        let config = Box::new(live_config.read().clone());
        Self::from_snapshot_with_tui_env_bound(
            &config,
            live_config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            exclude_memory,
            tui_env,
            sop_engine,
            sop_audit,
            principal_allowed_tools,
            None,
            acp_session_store,
            binding,
        )
        .await
    }

    /// Compose an ACP backchannel agent from its session's capability sources.
    /// The prepared memory belongs to this agent. Delegates inherit the capability
    /// sources and resolve their target agent's memory at admission.
    #[allow(clippy::too_many_arguments)]
    pub async fn from_acp_session_with_capabilities(
        config: &Config,
        agent_alias: &str,
        workspace: &Path,
        session_memory: Arc<dyn Memory>,
        initialize_mcp: bool,
        exclude_memory: bool,
        capabilities: &crate::composition::RuntimeCapabilities,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        canvas: Option<tools::CanvasStore>,
        store: Option<Arc<zeroclaw_infra::acp_session_store::AcpSessionStore>>,
        live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
        execution: Option<AgentExecutionCapability>,
    ) -> Result<Self> {
        Self::build_with_capabilities(
            config,
            agent_alias,
            capabilities,
            Some(session_memory),
            CapabilityOrigin::Adapter,
            Some(workspace),
            initialize_mcp,
            true,
            exclude_memory,
            true,
            None,
            sop_engine,
            sop_audit,
            canvas,
            store,
            live_config,
            None,
            None,
            execution,
        )
        .await
    }

    /// Build an agent whose provider, memory, observer and supplied tools come
    /// from `capabilities` rather than from config factories.
    ///
    /// Otherwise the same construction as [`Agent::from_config`]: the runtime
    /// still resolves the agent's security policy, runtime adapter, model and
    /// tool policy from `config`. The source's vector is authoritative unless
    /// it explicitly selects native compatibility. `principal`
    /// reaches the provider source with every provider request this agent
    /// makes, including a later model switch.
    pub async fn from_config_with_capabilities(
        config: &Config,
        agent_alias: &str,
        capabilities: &crate::composition::RuntimeCapabilities,
        principal: Option<&zeroclaw_api::principal::PrincipalId>,
    ) -> Result<Self> {
        Self::build_with_capabilities(
            config,
            agent_alias,
            capabilities,
            None,
            CapabilityOrigin::Supplied { principal },
            None,
            true,
            false,
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn from_live_config_with_tui_env_with_capability(
        live_config: zeroclaw_config::live::LiveConfigHandle,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        tui_env: Option<std::collections::HashMap<String, String>>,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        execution_capability: Option<AgentExecutionCapability>,
    ) -> Result<Self> {
        let config = Box::new(live_config.read().clone());
        Self::from_snapshot_with_tui_env_with_capability(
            &config,
            live_config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            exclude_memory,
            tui_env,
            sop_engine,
            sop_audit,
            None,
            execution_capability,
            None,
        )
        .await
    }

    /// Retain the caller snapshot and canonical live policy through construction.
    #[allow(clippy::too_many_arguments)]
    #[doc(hidden)]
    pub async fn from_snapshot_with_tui_env_with_capability(
        config: &Config,
        live_config: zeroclaw_config::live::LiveConfigHandle,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        tui_env: Option<std::collections::HashMap<String, String>>,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        principal_allowed_tools: Option<Vec<String>>,
        execution_capability: Option<AgentExecutionCapability>,
        acp_session_store: Option<Arc<zeroclaw_infra::acp_session_store::AcpSessionStore>>,
    ) -> Result<Self> {
        Self::from_snapshot_with_tui_env_bound(
            config,
            live_config,
            agent_alias,
            session_cwd,
            initialize_mcp,
            exclude_memory,
            tui_env,
            sop_engine,
            sop_audit,
            principal_allowed_tools,
            execution_capability,
            acp_session_store,
            CapabilityBinding::ConfigBacked,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn from_snapshot_with_tui_env_bound(
        config: &Config,
        live_config: zeroclaw_config::live::LiveConfigHandle,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        exclude_memory: bool,
        tui_env: Option<std::collections::HashMap<String, String>>,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        principal_allowed_tools: Option<Vec<String>>,
        execution_capability: Option<AgentExecutionCapability>,
        acp_session_store: Option<Arc<zeroclaw_infra::acp_session_store::AcpSessionStore>>,
        binding: CapabilityBinding,
    ) -> Result<Self> {
        // Keep deep Agent construction off the transport's default worker stack.
        // Carry the caller's exact snapshot; rereading live config here would
        // invalidate its construction witness and split the route generation.
        let construction_admission = execution_capability
            .as_ref()
            .map(|capability| capability.admit(agent_alias))
            .transpose()?;
        let config = Box::new(config.clone());
        let handle = tokio::runtime::Handle::current();
        let agent_alias = agent_alias.to_string();
        let session_cwd = session_cwd.map(Path::to_path_buf);
        tokio::task::spawn_blocking(move || {
            // A cancelled caller cannot release the detached worker's lease.
            if let Some(admission) = &construction_admission {
                admission.revalidate()?;
            }
            let result = handle.block_on(Self::from_config_with_session_cwd_and_mcp_approval_mode(
                &config,
                &agent_alias,
                session_cwd.as_deref(),
                initialize_mcp,
                true,
                exclude_memory,
                false,
                tui_env,
                sop_engine,
                sop_audit,
                None,
                acp_session_store,
                Some(live_config.clone()),
                Some(live_config),
                principal_allowed_tools,
                execution_capability,
                binding,
            ));
            drop(construction_admission);
            result
        })
        .await
        .map_err(|join| anyhow::Error::msg(format!("agent construction task failed: {join}")))?
    }

    /// The snapshot constructors' shared builder. With
    /// [`CapabilityBinding::ConfigBacked`] it is the compatibility adapter:
    /// the config-backed capabilities reproduce the provider, memory and
    /// observer construction this path performed inline.
    #[allow(clippy::too_many_arguments)]
    async fn from_config_with_session_cwd_and_mcp_approval_mode(
        config: &Config,
        agent_alias: &str,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        approval_backchannel: bool,
        exclude_memory: bool,
        acp_delivery: bool,
        tui_env: Option<std::collections::HashMap<String, String>>,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        canvas_store: Option<tools::CanvasStore>,
        acp_session_store: Option<Arc<zeroclaw_infra::acp_session_store::AcpSessionStore>>,
        live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
        live_model_config: Option<zeroclaw_config::live::LiveConfigHandle>,
        principal_allowed_tools: Option<Vec<String>>,
        execution_capability: Option<AgentExecutionCapability>,
        binding: CapabilityBinding,
    ) -> Result<Self> {
        let (capabilities, principal, supplied) = match binding {
            CapabilityBinding::ConfigBacked => (
                crate::composition::RuntimeCapabilities::config_backed(config),
                None,
                false,
            ),
            CapabilityBinding::Supplied {
                capabilities,
                principal,
            } => (capabilities, principal, true),
        };
        let origin = if supplied {
            CapabilityOrigin::Supplied {
                principal: principal.as_ref(),
            }
        } else {
            CapabilityOrigin::Adapter
        };
        Self::build_with_capabilities(
            config,
            agent_alias,
            &capabilities,
            None,
            origin,
            session_cwd,
            initialize_mcp,
            approval_backchannel,
            exclude_memory,
            acp_delivery,
            tui_env,
            sop_engine,
            sop_audit,
            canvas_store,
            acp_session_store,
            live_config,
            live_model_config,
            principal_allowed_tools,
            execution_capability,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_with_capabilities(
        config: &Config,
        agent_alias: &str,
        capabilities: &crate::composition::RuntimeCapabilities,
        session_memory: Option<Arc<dyn Memory>>,
        origin: CapabilityOrigin<'_>,
        session_cwd: Option<&Path>,
        initialize_mcp: bool,
        approval_backchannel: bool,
        exclude_memory: bool,
        acp_delivery: bool,
        tui_env: Option<std::collections::HashMap<String, String>>,
        sop_engine: Option<SopEngineHandle>,
        sop_audit: Option<SopAuditHandle>,
        canvas_store: Option<tools::CanvasStore>,
        acp_session_store: Option<Arc<zeroclaw_infra::acp_session_store::AcpSessionStore>>,
        live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
        live_model_config: Option<zeroclaw_config::live::LiveConfigHandle>,
        // The caller principal's tool selector (RFC 7141 composition by
        // intersection): `None` = unrestricted, `Some(list)` keeps only the
        // named tools from the assembled surface (empty = a tool-less
        // agent). Fed by the RPC dispatcher from the resolved grants.
        principal_allowed_tools: Option<Vec<String>>,
        execution_capability: Option<AgentExecutionCapability>,
    ) -> Result<Self> {
        let agent_cfg = config
            .agent(agent_alias)
            .with_context(|| format!("agents.{agent_alias} is not configured"))?;
        let risk_profile = config
            .risk_profile_for_agent(agent_alias)
            .with_context(|| {
                format!(
                    "agents.{agent_alias}.risk_profile does not name a configured risk_profiles entry"
                )
            })?;

        let observer: Arc<dyn Observer> = Arc::clone(&capabilities.observer);
        let tui_path = tui_env
            .as_ref()
            .and_then(|env| env.get("PATH"))
            .map(OsStr::new);
        let runtime: Arc<dyn platform::RuntimeAdapter> = Arc::from(
            platform::create_runtime_with_path(&config.runtime, tui_path)?,
        );
        // Per-agent workspace becomes the SecurityPolicy boundary
        // (file_read/write/edit + shell tool jail to the agent's own
        // dir). The session-cwd override still wins so ACP sessions
        // can pin tool path resolution to an IDE-provided cwd.
        let agent_workspace = config.agent_workspace_dir(agent_alias);
        // Create the per-agent workspace dir on demand so bootstrap
        // file writes (and downstream markdown-memory backends) don't
        // hit ENOENT on a fresh install.
        if let Err(e) = tokio::fs::create_dir_all(&agent_workspace).await {
            ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"agent": agent_alias, "workspace": agent_workspace.display().to_string(), "e": e.to_string()})), "Failed to create per-agent workspace dir (continuing): ");
        }
        if let Err(e) = crate::agent::personality::seed_default_personality(
            config,
            agent_alias,
            &agent_workspace,
        )
        .await
        {
            ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"agent": agent_alias, "workspace": agent_workspace.display().to_string(), "e": e.to_string()})), "Failed to ensure per-agent bootstrap files (continuing with whatever exists): ");
        }
        let security = Arc::new({
            // Use for_agent so the runtime profile (max_actions_per_hour,
            // shell_timeout_secs, etc.) is applied — from_risk_profile passes
            // None for the runtime profile and silently falls back to the
            // schema default of 20 actions/hour regardless of config.
            let mut policy = SecurityPolicy::for_agent(config, agent_alias).with_context(|| {
                format!("agents.{agent_alias}: failed to build security policy")
            })?;
            if let Some(cwd) = session_cwd {
                policy.workspace_dir = cwd.to_path_buf();
                policy.allowed_roots.push(agent_workspace.clone());
            }
            policy
        });

        let (provider_name, provider_alias, agent_model_provider) =
            match config.resolved_model_provider_for_agent(agent_alias) {
                Some(resolved) => (resolved.0, resolved.1, Some(resolved.2)),
                None => {
                    let agent_ref = agent_cfg.model_provider.as_str();
                    if !agent_ref.is_empty() {
                        anyhow::bail!(
                            "agents.{agent_alias}.model_provider = \"{agent_ref}\" does not \
                             resolve to a configured [providers.models.<type>.<alias>] entry"
                        );
                    }
                    // V3 schema requires every agent to set model_provider.
                    // Empty is a config error rather than a silent fallback.
                    anyhow::bail!(
                        "agents.{agent_alias}.model_provider is empty — set it to a \
                         configured \"<type>.<alias>\" (e.g. \"anthropic.{agent_alias}\")"
                    );
                }
            };
        let memory = match session_memory {
            Some(memory) => memory,
            None => capabilities.agent_memory(config, agent_alias).await?,
        };

        let tool_config = Arc::new(config.clone());
        let tool_request = crate::composition::ToolRequest {
            config: &tool_config,
            agent_alias,
            security: &security,
            runtime: &runtime,
            memory: &memory,
        };
        let selected_recipe = capabilities.tools.native_recipe(&tool_request)?;
        let construction = if selected_recipe.is_some() {
            crate::composition::RegistryConstruction::NativeCompat
        } else {
            crate::composition::RegistryConstruction::SuppliedOnly
        };
        // Only native tool construction needs a locally built SOP engine.
        // Reuse the exact initial memory Arc; caller-owned handles are unchanged.
        let (sop_engine, sop_audit) = match (sop_engine, sop_audit) {
            (None, None)
                if construction == crate::composition::RegistryConstruction::NativeCompat
                    && config.sop.runtime_enabled() =>
            {
                match crate::ports::sop::sop_port().build_sop_engine(
                    config,
                    Arc::clone(&memory),
                    execution_capability.clone(),
                ) {
                    Some((engine, audit)) => (Some(engine), Some(audit)),
                    None => (None, None),
                }
            }
            supplied => supplied,
        };
        let acp_sessions =
            acp_session_store.map(|store| tools::AcpSessionReadView::new(store, agent_alias));
        let tui_env = tui_env.map(Arc::new);
        let all_tools_result = match selected_recipe {
            Some(recipe) => recipe(crate::composition::NativeRecipeInputs {
                request: &tool_request,
                workspace_dir: &security.workspace_dir,
                canvas_store,
                is_subagent_caller: false,
                forwarded_environment: tui_env.clone(),
                sop_engine,
                sop_audit,
                live_config: live_config.clone(),
                execution_capability,
                acp_sessions,
            })?,
            None => tools::supplied_registry_base()?,
        };
        let crate::composition::PreparedRegistry {
            built: all_tools_result,
            construction,
            supplied_tail,
        } = capabilities.prepare_registry(
            all_tools_result,
            construction,
            &tool_request,
            origin.principal(),
        )?;
        let skills = if construction == crate::composition::RegistryConstruction::NativeCompat {
            crate::ports::skills::skill_port().load_skills_for_agent(config, agent_alias)
        } else {
            Vec::new()
        };
        // Captured before `assemble` consumes the result: the concrete delegate
        // instance this registry built. `route_memory_to_principal` binds the
        // session owner to it, RPC admission binds its child registries to the
        // originating credential's live authority, and live-config regressions
        // drive its nested-registry construction through it.
        let built_delegate_tool = all_tools_result.delegate_tool.clone();
        // Capture before `runtime` is moved into `ScopedAssembly`.
        let shell_profile = runtime.shell_profile();
        let assembled = crate::tools::scoped::ScopedToolRegistry::assemble_prepared(
            crate::tools::scoped::ScopedAssembly {
                config,
                agent_alias,
                security: &security,
                built: all_tools_result,
                skills: &skills,
                runtime,
                // The principal's tool selector must gate deferred/MCP
                // tools too, not only the static registry narrowed by
                // `.allowed_tools()` below. `caller_allowed` is exact-match
                // (no `<server>__<tool>` auto-admit escape), so an empty
                // principal list denies every MCP tool and a named list
                // admits only the named ones.
                caller_allowed: principal_allowed_tools.as_deref(),
                connect_mcp: initialize_mcp,
                connect_peripherals: false,
                exclude_memory,
                acp_delivery,
                list_deferred_mcp_specs: false,
                emit_assembly_logs: true,
                // `from_config` is the Agent (gateway / library) construction
                // path: no cross-turn reuse contract, so the per-call
                // `connect_all` is the correct choice. The daemon heartbeat
                // worker is the only `mcp_registry` supplier.
                mcp_registry: None,
            },
            construction,
            supplied_tail,
        )
        .await;
        // The Agent injects two distinct MCP prompt slots: `mcp_deferred_section` (the
        // deferred tool-search listing) and `mcp_pinned` (pinned resources, kept as
        // attributed blocks so live narrowing can prune them).
        // `assemble` surfaces the two atomically, so from_config threads each into its
        // own slot below - no duplication, and the deferred advertisement the
        // regression suite asserts is preserved.
        let deferred_section = assembled.deferred_section().to_string();
        let pinned_blocks = assembled.pinned_blocks().to_vec();
        let crate::tools::scoped::ScopedAssembled {
            mut registry,
            delegate_handle: _,
            ask_user_handle,
            reaction_handle,
            poll_handle,
            escalate_handle,
            channel_room_handle,
            activated_handle,
            tool_search_handle,
            // from_config performs no per-turn tool_filter_groups filtering
            // itself, so mcp_tool_names is dropped here along with `registry`'s
            // already-consumed sibling fields via `..`.
            ..
        } = assembled;
        // Nested delegation has no principal-agent ceiling parameter yet. A
        // constrained principal can still use its correctly narrowed session,
        // but cannot enter either bounded or independent delegation and lose
        // that ceiling.
        if principal_allowed_tools.is_some() {
            registry.retain(|tool| !tool.requires_unrestricted_principal());
        }
        // Thread the sealed registry straight to the builder - `.tools(...)` now
        // takes a `ScopedToolRegistry`, so no `into_inner()` unwrap here.
        let tools = registry;

        let model_name = match agent_model_provider
            .and_then(|e| e.model.as_deref())
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            Some(m) => m.to_string(),
            None => anyhow::bail!(
                "agents.{agent_alias}.model_provider resolves to a model_provider entry \
                 with no `model` set. Configure [providers.models.{provider_name}.<alias>] \
                 model = \"...\".",
            ),
        };

        let provider_ref = format!("{provider_name}.{provider_alias}");
        let principal = origin.principal();
        let model_provider = capabilities.model_provider(&crate::composition::ProviderRequest {
            config,
            agent_alias,
            provider_ref: None,
            model: Some(&model_name),
            principal,
        })?;
        let model_route_resolver = zeroclaw_providers::model_route_resolver(
            &provider_ref,
            &config.model_routes,
            &model_name,
        );

        let tool_dispatcher =
            tool_dispatcher_for_provider(agent_cfg, model_provider.as_ref(), &model_name);

        let response_cache = if config.memory.response_cache_enabled {
            zeroclaw_memory::response_cache::ResponseCache::with_hot_cache(
                &config.data_dir,
                config.memory.response_cache_ttl_minutes,
                config.memory.response_cache_max_entries,
                config.memory.response_cache_hot_entries,
            )
            .ok()
            .map(Arc::new)
        } else {
            None
        };

        let approval_manager = if approval_backchannel {
            ApprovalManager::for_non_interactive_backchannel(risk_profile)
        } else {
            ApprovalManager::for_non_interactive(risk_profile)
        };

        // Daemon-backed agents resolve limits from a generation CELL rather than
        // directly from `live_config`. Callers with an acknowledged model
        // refresh transaction may supply `live_model_config`; direct ACP/WS
        // callers omit it so provider, route resolver, and limits all remain on
        // the construction generation until reconnect. The separate
        // `live_config` handle remains available to tools and history policy.
        // `config` is the immutable snapshot captured by the live constructor
        // before async setup. Seed the generation cell from that same snapshot
        // so provider/resolver/limits cannot be split across two commits.
        let config_generation: Option<ConfigGeneration> = live_config
            .as_ref()
            .map(|_| Arc::new(parking_lot::RwLock::new(Arc::new(config.clone()))));
        let live_config_for_generation = live_model_config;

        let context_limits_resolver: ContextLimitsResolver =
            if let Some(generation) = config_generation.as_ref().map(Arc::clone) {
                Arc::new(Agent::context_generation_limits_resolver(
                    generation,
                    agent_alias.to_string(),
                ))
            } else {
                let limit_config = config.clone();
                let limit_agent_alias = agent_alias.to_string();
                Arc::new(move |provider_ref, model| {
                    limit_config.resolved_context_limits_for_route(
                        &limit_agent_alias,
                        provider_ref,
                        model,
                    )
                })
            };

        let structured_history_turn_limit_resolver: Arc<dyn Fn() -> usize + Send + Sync> =
            if let Some(cap_config) = live_config.clone() {
                let cap_agent_alias = agent_alias.to_string();
                Arc::new(move || {
                    cap_config
                        .read()
                        .effective_structured_max_history_messages(&cap_agent_alias)
                })
            } else {
                let max = config.effective_structured_max_history_messages(agent_alias);
                Arc::new(move || max)
            };

        let builder = Agent::builder();
        let builder = builder.delegate_tool(built_delegate_tool);
        let mut builder = builder
            .model_provider(model_provider)
            .allowed_tools(principal_allowed_tools)
            .tools(tools)
            .memory(memory.clone())
            .memory_security(Arc::clone(&security))
            .observer(observer)
            .response_cache(response_cache)
            .tool_dispatcher(tool_dispatcher)
            .memory_inject_cfg(
                crate::agent::memory_inject::MemoryInjectConfig::from_memory_config(
                    &config.memory,
                    config.effective_memory_recall_limit(agent_alias),
                ),
            )
            .prompt_builder(SystemPromptBuilder::with_defaults())
            .shell_profile(shell_profile)
            .config(
                config
                    .resolved_agent_config(agent_alias)
                    .unwrap_or_else(|| agent_cfg.clone()),
            )
            .structured_history_turn_limit_resolver(structured_history_turn_limit_resolver)
            .context_limits_resolver(context_limits_resolver)
            .multimodal_config(config.multimodal.clone())
            .agent_alias(agent_alias.to_string())
            .model_name(model_name)
            // Store the full "type.alias" ref so the live provider identity
            // (attribution_fields().1) carries the same key the config
            // provider registry is keyed by, and wire-emission paths can
            // resolve model_context_window / cost pricing for the provider
            // that actually served the call.
            .model_provider_name(provider_ref.clone())
            .temperature(agent_model_provider.and_then(|e| e.temperature))
            .workspace_dir(security.workspace_dir.clone())
            .agent_workspace_dir(agent_workspace.clone())
            .classification_config(config.query_classification.clone())
            .model_route_resolver(model_route_resolver)
            .identity_config(agent_cfg.identity.clone())
            .skills(skills)
            .skills_prompt_mode(config.effective_skills_prompt_mode(agent_alias))
            .auto_save(config.memory.auto_save)
            .exclude_memory(exclude_memory)
            .security(Arc::clone(&security))
            .security_summary(Some(security.prompt_summary()))
            .autonomy_level(risk_profile.level)
            .approval_route(risk_profile.approval_route.clone())
            .activated_tools(activated_handle)
            .mcp_deferred_section(Some(deferred_section))
            .mcp_pinned_blocks(pinned_blocks)
            .hook_runner(if config.hooks.enabled {
                Some(Arc::new(crate::hooks::HookRunner::from_root_config(config)))
            } else {
                None
            })
            .approval_manager(Some(Arc::new(approval_manager)))
            // The switch snapshot is seeded from the SAME generation the limits
            // resolver above reads, and both are republished together by
            // `sync_config_generation`.
            .provider_switch_config(ProviderSwitchConfig {
                config: Some(
                    config_generation
                        .as_ref()
                        .map_or_else(|| Arc::new(config.clone()), |cell| Arc::clone(&cell.read())),
                ),
                live_config: live_config.clone(),
                live: live_config_for_generation,
            });
        if let Some(generation) = config_generation {
            builder = builder.config_generation(generation);
        }
        if let CapabilityOrigin::Supplied { principal } = origin {
            builder = builder.supplied_capabilities(crate::composition::BoundCapabilities {
                capabilities: capabilities.clone(),
                principal: principal.cloned(),
            });
        }
        let mut agent = builder.build()?;

        agent.forwarded_environment = tui_env;
        agent.tool_search = tool_search_handle;

        // Wire per-tool channel-map handles into the agent so callers (e.g.
        // the ACP server) can register back-channels after construction.
        agent.channel_handles = AgentChannelHandles {
            ask_user: ask_user_handle,
            channel_room: channel_room_handle,
            reaction: reaction_handle,
            poll: poll_handle,
            escalate: escalate_handle,
        };

        Ok(agent)
    }

    #[doc(hidden)]
    pub fn forwarded_environment(&self) -> Option<crate::tools::ForwardedEnvironment> {
        self.forwarded_environment.clone()
    }

    fn trim_history(&mut self, turn_id: Option<&str>) -> Option<HistoryTrimNotice> {
        let max_turns = self
            .structured_history_turn_limit_resolver
            .as_ref()
            .map_or(self.config.resolved.max_history_messages, |resolve| {
                resolve()
            });
        let result = crate::agent::history_trim::trim_conversation_to_recent_turns(
            std::mem::take(&mut self.history),
            max_turns,
            self.history_has_trim_breadcrumb,
        );
        self.history = result.history;
        if !result.trimmed {
            return None;
        }

        crate::agent::history_trim::insert_conversation_breadcrumb(&mut self.history);
        self.history_has_trim_breadcrumb = true;
        self.history_trim_generation = self.history_trim_generation.wrapping_add(1);
        let reason = crate::i18n::get_required_cli_string("history-trim-reason-message-cap");
        let channel = self.channel_name.clone();
        let agent_alias = self.observer_agent_alias();
        let turn_id = turn_id.map(str::to_owned);

        {
            let scope_span = ::zeroclaw_log::info_span!(
                target: "zeroclaw_log_internal_scope",
                "zeroclaw_scope",
                agent_alias = ::zeroclaw_log::field::Empty,
                channel = %channel,
                trace_id = ::zeroclaw_log::field::Empty,
            );
            if let Some(agent_alias) = agent_alias.as_deref() {
                scope_span.record("agent_alias", agent_alias);
            }
            if let Some(turn_id) = turn_id.as_deref() {
                scope_span.record("trace_id", turn_id);
            }
            let _scope_guard = scope_span.enter();
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Complete)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_outcome(::zeroclaw_log::EventOutcome::Success)
                    .with_attrs(::serde_json::json!({
                        "max_history_turns": max_turns,
                        "dropped_messages": result.dropped_messages,
                        "dropped_turns": result.dropped_turns,
                        "kept_turns": result.kept_turns,
                        "remaining_messages": self.history.len(),
                    })),
                "trim_history: dropped oldest whole turns"
            );
        }

        self.observer.record_event(&ObserverEvent::HistoryTrimmed {
            dropped_messages: result.dropped_messages,
            kept_turns: result.kept_turns,
            reason: reason.clone(),
            channel: Some(channel),
            agent_alias,
            turn_id,
            // Message-limit trims carry no token accounting.
            token_budget: None,
            tokens_before: None,
            tokens_after: None,
            tokens_before_source: None,
            tokens_after_source: None,
            unsatisfiable_floor: None,
        });

        Some(HistoryTrimNotice {
            dropped_messages: result.dropped_messages,
            dropped_turns: result.dropped_turns,
            kept_turns: result.kept_turns,
            reason,
            retained_context: self.retained_context_snapshot(),
        })
    }

    fn append_receipts_block(
        &self,
        response: String,
        scope: Option<&crate::agent::tool_receipts::ReceiptScope>,
    ) -> String {
        if !self.config.resolved.tool_receipts.show_in_response {
            return response;
        }
        let Some(scope) = scope else {
            return response;
        };
        let block = {
            let receipts = scope.collector().lock().unwrap_or_else(|e| e.into_inner());
            crate::agent::tool_receipts::render_receipts_block(&receipts)
        };
        match block {
            Some(block) => {
                if response.is_empty() {
                    block
                } else {
                    format!("{response}\n\n{block}")
                }
            }
            None => response,
        }
    }

    /// Append a user-visible notice when the resilient provider wrapper served
    /// this turn with a different model or provider than requested (silent
    /// model downgrade, e.g. a `fallback_models` entry kicking in). The record
    /// is consumed from the `zeroclaw_providers::reliable` task-local (single
    /// source of truth); nothing is stored.
    ///
    /// The notice is BOTH appended to the returned response (rendered by
    /// consumers of the final text, e.g. the gateway web UI's `done` frame)
    /// and streamed as a trailing [`TurnEvent::Chunk`] (rendered by streaming
    /// consumers that discard the final text on a clean finish, e.g. the
    /// ZeroCode TUI).
    ///
    /// A safeguard notice composed from the original request replaces this
    /// generic notice; a server-side safeguard notice does not, because the
    /// generic record is then the only presentation of the ordinary leg that
    /// preceded it. The safeguard notice itself is rendered by the caller.
    async fn append_model_fallback_notice(
        response: String,
        fallback: Option<&zeroclaw_providers::reliable::ProviderFallbackInfo>,
        safeguard: Option<&zeroclaw_providers::SafeguardFallbackNotice>,
        event_tx: &tokio::sync::mpsc::Sender<TurnEvent>,
    ) -> String {
        let fallback = zeroclaw_providers::visible_provider_fallback(fallback, safeguard);
        let with_notice = Self::format_model_fallback_notice(response.clone(), fallback);
        if with_notice == response {
            return response;
        }
        let Some(delta) = with_notice.strip_prefix(&response) else {
            return response;
        };
        let delta = delta.to_string();
        let _ = event_tx.send(TurnEvent::Chunk { delta }).await;
        with_notice
    }

    fn format_model_fallback_notice(
        response: String,
        fallback: Option<&zeroclaw_providers::reliable::ProviderFallbackInfo>,
    ) -> String {
        let Some(fallback) = fallback else {
            return response;
        };
        // The wrapper also records plain retries (attempt > 0 on the primary
        // entry); an identical requested/served pair is not a downgrade.
        if fallback.actual_provider == fallback.requested_provider
            && fallback.actual_model == fallback.requested_model
        {
            return response;
        }
        let notice = crate::i18n::get_required_cli_string_with_args(
            "turn-model-fallback-notice",
            &[
                ("requested_model", fallback.requested_model.as_str()),
                ("requested_provider", fallback.requested_provider.as_str()),
                ("actual_model", fallback.actual_model.as_str()),
                ("actual_provider", fallback.actual_provider.as_str()),
            ],
        );
        if response.is_empty() {
            notice
        } else {
            format!("{response}\n\n{notice}")
        }
    }

    fn build_system_prompt(&self) -> Result<String> {
        self.build_system_prompt_with_dispatcher(self.tool_dispatcher.as_ref())
    }

    fn tool_protocol_prompts(&self) -> Result<Arc<crate::agent::turn::ToolProtocolPrompts>> {
        Ok(Arc::new(
            crate::agent::turn::ToolProtocolPrompts::with_max_chars(
                // The turn may switch transport after construction: keep both
                // variants complete (0 = no cap, as in `finalize_system_prompt`)
                // and cap the provider-bound request after the swap.
                self.build_system_prompt_with_dispatcher_and_cap(&NativeToolDispatcher, 0)?,
                self.build_system_prompt_with_dispatcher_and_cap(&XmlToolDispatcher, 0)?,
                self.config.resolved.max_system_prompt_chars,
            ),
        ))
    }

    fn build_system_prompt_with_dispatcher(
        &self,
        dispatcher: &dyn ToolDispatcher,
    ) -> Result<String> {
        self.build_system_prompt_with_dispatcher_and_cap(
            dispatcher,
            self.config.resolved.max_system_prompt_chars,
        )
    }

    fn build_system_prompt_with_dispatcher_and_cap(
        &self,
        dispatcher: &dyn ToolDispatcher,
        max_chars: usize,
    ) -> Result<String> {
        let expose_text_tool_protocol =
            !self.config.resolved.strict_tool_parsing || dispatcher.should_send_tool_specs();
        let no_tools: Vec<Box<dyn Tool>> = Vec::new();
        // Both arms resolve to `&[Box<dyn Tool>]`: the sealed registry derefs to
        // the same slice the raw `Vec` used to expose, so downstream prompt
        // construction is unchanged.
        let prompt_tools: &[Box<dyn Tool>] = if expose_text_tool_protocol {
            &self.tools
        } else {
            &no_tools
        };
        let instructions = dispatcher.prompt_instructions(prompt_tools);
        let hidden_builtin_names = self.tools.hidden_builtin_names();
        // Prompt policy facts come from the same ApprovalManager the
        // execution gate consults (borrowed, render-time). A builder without
        // a manager retains its legacy autonomy fallback but cannot name
        // `always_ask` exceptions it does not own.
        let (prompt_autonomy_level, prompt_always_ask) = match self.approval_manager.as_deref() {
            Some(mgr) => (mgr.autonomy_level(), mgr.always_ask_tools()),
            None => (self.autonomy_level, Vec::new()),
        };
        let identity_snapshot = if let Some(snapshot) = self.identity_snapshot.get() {
            std::borrow::Cow::Borrowed(snapshot.text.as_str())
        } else {
            let fresh = crate::agent::prompt::render_identity_snapshot(
                Some(&self.identity_config),
                &self.agent_workspace_dir,
                self.inject_memory,
            )?;
            if fresh.is_empty() {
                std::borrow::Cow::Owned(fresh.text)
            } else {
                std::borrow::Cow::Borrowed(
                    self.identity_snapshot.get_or_init(|| fresh).text.as_str(),
                )
            }
        };
        let ctx = PromptContext {
            identity_snapshot: Some(identity_snapshot.as_ref()),
            workspace_dir: &self.workspace_dir,
            agent_workspace_dir: &self.agent_workspace_dir,
            model_name: &self.model_name,
            tools: prompt_tools,
            hidden_builtin_names: Some(&hidden_builtin_names),
            skills: &self.skills,
            skills_prompt_mode: self.skills_prompt_mode,
            identity_config: Some(&self.identity_config),
            interaction: self.interaction_context.as_ref(),
            dispatcher_instructions: &instructions,
            sends_native_tool_specs: dispatcher.should_send_tool_specs()
                && !prompt_tools.is_empty(),
            security_summary: self.security_summary.clone(),
            autonomy_level: prompt_autonomy_level,
            inject_memory: self.inject_memory,
            shell_profile: self.shell_profile.clone(),
        };
        let mut prompt = self
            .prompt_builder
            .build_with_approval_policy(&ctx, &prompt_always_ask)?;
        let receipts = &self.config.resolved.tool_receipts;
        if receipts.enabled && receipts.inject_system_prompt {
            prompt.push_str(crate::agent::tool_receipts::SYSTEM_PROMPT_ADDENDUM);
        }
        let deferred_section = if self.tools.iter().any(|tool| tool.name() == "tool_search") {
            self.tool_search.as_ref().map_or_else(
                || self.mcp_deferred_section.clone(),
                |search| search.deferred_prompt_section(),
            )
        } else {
            String::new()
        };
        if !deferred_section.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(&deferred_section);
        }
        let pinned_section =
            zeroclaw_tools::mcp_context::render_pinned_resources_section(&self.mcp_pinned);
        if !pinned_section.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(&pinned_section);
        }
        // Keep the runtime orientation at the end of the complete prompt so
        // truncation cannot retain an earlier copy and append a second one.
        append_timestamp_orientation(&mut prompt);
        // Match the channel/CLI prompt path: cap the fully assembled prompt,
        // including dispatcher instructions, receipts, and MCP sections.
        Ok(crate::agent::system_prompt::finalize_system_prompt(
            prompt, max_chars,
        ))
    }

    /// Put the system prompt at the head of history when it is missing: a
    /// new session, or a restored one whose seed-time build failed (seeding
    /// keeps the conversation either way). A build error fails the turn
    /// rather than sending the conversation without its instructions.
    fn ensure_system_prompt(&mut self) -> Result<()> {
        if matches!(
            self.history.first(),
            Some(ConversationMessage::Chat(message)) if message.role == "system"
        ) {
            return Ok(());
        }
        let system_prompt = self.build_system_prompt()?;
        self.history.insert(
            0,
            ConversationMessage::Chat(ChatMessage::system(system_prompt)),
        );
        Ok(())
    }

    fn rebuild_system_prompt_for_dispatcher(
        &mut self,
        dispatcher: &dyn ToolDispatcher,
    ) -> Result<()> {
        let new_prompt = self.build_system_prompt_with_dispatcher(dispatcher)?;
        let Some(ConversationMessage::Chat(first)) = self.history.first_mut() else {
            return Ok(());
        };
        if first.role != "system" {
            return Ok(());
        }
        first.content = new_prompt;
        Ok(())
    }

    fn rebuild_streamed_system_prompt_for_active_provider(
        &mut self,
        loop_history: &mut [ChatMessage],
    ) -> Result<()> {
        let dispatcher = tool_dispatcher_for_provider(
            &self.config,
            self.model_provider.as_ref(),
            &self.model_name,
        );
        self.rebuild_system_prompt_for_dispatcher(dispatcher.as_ref())?;

        let Some(ConversationMessage::Chat(persisted)) = self.history.first() else {
            return Ok(());
        };
        let Some(active) = loop_history
            .first_mut()
            .filter(|message| message.role == "system")
        else {
            return Ok(());
        };
        active.content.clone_from(&persisted.content);
        Ok(())
    }

    /// This agent's provider source for its vision route: the supplied
    /// source and principal of a capability-built agent, or `None` for an
    /// adapter-built agent, which keeps the config-built vision route.
    fn vision_provider_source(&self) -> Option<crate::agent::turn::VisionProviderSource<'_>> {
        self.supplied_capabilities.as_ref().map(|supplied| {
            crate::agent::turn::VisionProviderSource::from_binding(supplied, &self.agent_alias)
        })
    }

    fn try_apply_model_switch(
        &mut self,
        current_effective_model: &str,
        routed_provider_name: Option<&str>,
        new_model_provider: String,
        new_model: String,
    ) -> Option<String> {
        // A turn-local provider can serve the same model name as the session
        // provider. An explicit switch must still install the requested handle.
        if routed_provider_name.is_none()
            && new_model_provider == self.model_provider_name
            && new_model == current_effective_model
        {
            return None;
        }

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!(
                "Model switch detected in turn_streamed: {} {} -> {} {}",
                routed_provider_name.unwrap_or(&self.model_provider_name),
                current_effective_model,
                new_model_provider,
                new_model
            )
        );

        let switch_outcome: anyhow::Result<(
            Box<dyn ModelProvider>,
            Arc<zeroclaw_providers::router::ModelRouteResolver>,
        )> = match (
            self.provider_switch_config
                .as_ref()
                .and_then(|cfg| cfg.config.as_ref()),
            self.supplied_capabilities.as_ref(),
        ) {
            // A capability-built agent asks the source it was built from, so a
            // switch cannot step outside the embedder's providers.
            (Some(full_config), Some(supplied)) => supplied
                .capabilities
                .providers
                .switched_model_provider(&crate::composition::ProviderRequest {
                    config: full_config,
                    agent_alias: &self.agent_alias,
                    provider_ref: Some(&new_model_provider),
                    model: Some(&new_model),
                    principal: supplied.principal.as_ref(),
                })
                .map(|provider| {
                    (
                        Box::new(provider) as Box<dyn ModelProvider>,
                        zeroclaw_providers::model_route_resolver(
                            &new_model_provider,
                            &full_config.model_routes,
                            &new_model,
                        ),
                    )
                }),
            (Some(full_config), None) => config_switch_provider(
                full_config.as_ref(),
                &self.agent_alias,
                &new_model_provider,
                &new_model,
            ),
            (None, _) => Err(anyhow::Error::msg(
                "model_switch requested but agent has no provider_switch_config; \
                 cannot rebuild provider safely",
            )),
        };

        match switch_outcome {
            Ok((new_prov, new_route_resolver)) => {
                // Commit state only after the provider was built
                // successfully.
                self.model_provider = new_prov;
                self.model_route_resolver = new_route_resolver;
                self.model_provider_name = new_model_provider;
                self.model_name = new_model.clone();
                Some(new_model)
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"err": e.to_string()})),
                    &format!(
                        "Failed to apply model_switch in turn_streamed; staying on {} {}",
                        self.model_provider_name, current_effective_model
                    )
                );
                None
            }
        }
    }

    fn classify_model(&self, user_message: &str) -> Result<TurnModelSelection> {
        let resolved_agent = self
            .full_config()
            .and_then(|config| config.resolved_agent_config(&self.agent_alias));
        let effort_policy = resolved_agent.as_ref().map_or_else(
            || self.config.resolved.effort_routing.as_ref(),
            |agent| agent.resolved.effort_routing.as_ref(),
        );

        if !self.automatic_model_routing && effort_policy.is_some() {
            return Ok(TurnModelSelection {
                selector: self.model_name.clone(),
                allowed_provider_refs: None,
            });
        }

        if let Some(policy) = effort_policy {
            let config = self.full_config().ok_or_else(|| {
                anyhow::Error::msg(
                    "effort routing is enabled but the agent has no model-route config snapshot",
                )
            })?;
            let selection = super::eval::resolve_effort_route(
                policy,
                &config.model_routes,
                user_message,
            )
            .ok_or_else(|| {
                anyhow::Error::msg(
                    "effort routing is enabled but its local/cloud hints are missing or ambiguous",
                )
            })?;
            let selector = format!("hint:{}", selection.route.hint);
            let installed_route = self.model_route_resolver.resolve(&selector);
            if installed_route.provider_name != selection.route.model_provider
                || installed_route.model != selection.route.model
            {
                return Err(anyhow::Error::msg(
                    "effort routing changed after this provider generation was installed; retry after the model configuration refresh completes",
                ));
            }
            super::eval::log_effort_route_selection(&selection, user_message.len(), "agent");
            return Ok(TurnModelSelection {
                selector,
                allowed_provider_refs: Some(Arc::new(selection.allowed_provider_refs)),
            });
        }

        if let Some(decision) =
            super::classifier::classify_with_decision(&self.classification_config, user_message)
            && self.model_route_resolver.has_hint(&decision.hint)
        {
            let resolved_model = self
                .model_route_resolver
                .configured_model_for_hint(&decision.hint)
                .unwrap_or("unknown");
            ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(::serde_json::json!({"hint": decision.hint.as_str(), "model": resolved_model, "rule_priority": decision.priority, "message_length": user_message.len()})), "Classified message route");
            return Ok(TurnModelSelection {
                selector: format!("hint:{}", decision.hint),
                allowed_provider_refs: None,
            });
        }

        // Fallback: auto-classify by complexity when no rule matched.
        if let Some(ref ac) = self.config.resolved.auto_classify {
            let tier = super::eval::estimate_complexity(user_message);
            if let Some(hint) = ac.hint_for(tier)
                && self.model_route_resolver.has_hint(hint)
            {
                ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(::serde_json::json!({"hint": hint, "complexity": format!("{:?}", tier), "message_length": user_message.len()})), "Auto-classified by complexity");
                return Ok(TurnModelSelection {
                    selector: format!("hint:{hint}"),
                    allowed_provider_refs: None,
                });
            }
        }

        Ok(TurnModelSelection {
            selector: self.model_name.clone(),
            allowed_provider_refs: None,
        })
    }

    fn resolve_turn_route(&self, user_message: &str) -> Result<ResolvedTurnRoute> {
        let selection = self.classify_model(user_message)?;
        let selected_route = self.model_route_resolver.resolve(&selection.selector);
        let mut dispatch_model = selection.selector;
        let mut provider = None;
        if let Some(binding) = &self.supplied_capabilities
            && selected_route.kind == zeroclaw_providers::router::RouteResolutionKind::MatchedHint
        {
            let config = self.full_config().ok_or_else(|| {
                anyhow::Error::msg("a supplied model route requires the agent's config snapshot")
            })?;
            let scoped_config = selection
                .allowed_provider_refs
                .as_deref()
                .map(|allowed| super::loop_::effort_scoped_provider_config(config, allowed));
            provider = Some(binding.capabilities.model_provider(
                &crate::composition::ProviderRequest {
                    config: scoped_config.as_deref().unwrap_or(config),
                    agent_alias: &self.agent_alias,
                    provider_ref: Some(&selected_route.provider_name),
                    model: Some(&selected_route.model),
                    principal: binding.principal.as_ref(),
                },
            )?);
            dispatch_model = selected_route.model.clone();
        }
        Ok(ResolvedTurnRoute {
            dispatch_model,
            selected_route,
            allowed_provider_refs: selection.allowed_provider_refs,
            provider,
        })
    }

    fn replay_loop_messages(
        loop_messages: &[ChatMessage],
        injected: Option<MemoryPreambleTarget<'_>>,
    ) -> Vec<ConversationMessage> {
        // The turn engine injects the recalled-memory preamble onto the last
        // user message (`turn::mod.rs`'s `memory` handling, which records the
        // exact rendered block) for this turn's provider request only; it
        // must never land in durable/canonical history, which every call
        // site of this function feeds.
        //
        // The strip is positional, never content-discovered: only
        // `injected.index` is considered, and only when that message is
        // still a user-role message starting with the recorded preamble.
        // Inferring the target from text instead — scanning every message
        // for the preamble, even from the end — silently changes genuine
        // history in two reachable cases. First, the no-trim and streamed
        // callers replay pre-injection canonical clones alongside the
        // recorded preamble; when the user's original text starts with that
        // exact block, any content match strips genuine content from a
        // buffer the injector never touched (those callers now pass `None`).
        // Second, steering input appends newer user messages after the
        // injected one, so a reverse scan can select the steering message,
        // damaging it while leaving the injected memory in place. An older
        // genuine message equal to the block is likewise never considered.
        //
        // The content confirmation is belt-and-braces, not discovery: it
        // covers the trim dropping the injected message itself (the preamble
        // leaves with it, so there is nothing to clean) without touching an
        // unrelated message that shifted into the recorded position.
        let strip_at = injected.as_ref().and_then(|target| {
            loop_messages
                .get(target.index)
                .filter(|msg| msg.role == "user" && msg.content.starts_with(target.preamble))
                .map(|_| target.index)
        });
        let mut replayed: Vec<ConversationMessage> = Vec::with_capacity(loop_messages.len());
        let mut tool_names = std::collections::HashMap::<String, String>::new();
        let push_tool_results = |replayed: &mut Vec<ConversationMessage>,
                                 results: Vec<ToolResultMessage>| {
            if let Some(ConversationMessage::ToolResults(previous)) = replayed.last_mut() {
                previous.extend(results);
            } else {
                replayed.push(ConversationMessage::ToolResults(results));
            }
        };
        for (index, msg) in loop_messages.iter().enumerate() {
            if msg.role == "assistant"
                && let Ok(serde_json::Value::Object(obj)) =
                    serde_json::from_str::<serde_json::Value>(&msg.content)
                && let Some(calls) = obj.get("tool_calls").and_then(|c| c.as_array())
                && !calls.is_empty()
                && calls.iter().all(|c| {
                    c.get("id").is_some_and(serde_json::Value::is_string)
                        && c.get("name").is_some_and(serde_json::Value::is_string)
                })
            {
                let tool_calls: Vec<_> = calls
                    .iter()
                    .map(|c| zeroclaw_providers::ToolCall {
                        id: c
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        name: c
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        arguments: c
                            .get("arguments")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        extra_content: c.get("extra_content").filter(|v| !v.is_null()).cloned(),
                    })
                    .collect();
                for call in &tool_calls {
                    tool_names.insert(call.id.clone(), call.name.clone());
                }
                replayed.push(ConversationMessage::AssistantToolCalls {
                    text: obj
                        .get("content")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    tool_calls,
                    reasoning_content: obj
                        .get("reasoning_content")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                });
                continue;
            }
            if msg.role == "tool" {
                if let Ok(vals) = serde_json::from_str::<Vec<serde_json::Value>>(&msg.content) {
                    let results: Vec<ToolResultMessage> = vals
                        .into_iter()
                        .filter_map(|v| {
                            Some(ToolResultMessage {
                                tool_call_id: v.get("tool_call_id")?.as_str()?.to_string(),
                                content: v
                                    .get("content")
                                    .and_then(|c| c.as_str())
                                    .unwrap_or_default()
                                    .to_string(),
                                tool_name: tool_names
                                    .get(v.get("tool_call_id")?.as_str()?)
                                    .cloned()
                                    .unwrap_or_default(),
                            })
                        })
                        .collect();
                    if !results.is_empty() {
                        push_tool_results(&mut replayed, results);
                        continue;
                    }
                }
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&msg.content) {
                    let result = ToolResultMessage {
                        tool_call_id: v
                            .get("tool_call_id")
                            .and_then(|id| id.as_str())
                            .unwrap_or("unknown")
                            .to_string(),
                        content: v
                            .get("content")
                            .and_then(|c| c.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        tool_name: v
                            .get("tool_call_id")
                            .and_then(|id| id.as_str())
                            .and_then(|id| tool_names.get(id))
                            .cloned()
                            .unwrap_or_default(),
                    };
                    push_tool_results(&mut replayed, vec![result]);
                    continue;
                }
            }
            let stripped = if strip_at == Some(index) {
                crate::agent::memory_inject::strip_memory_context_preamble(
                    &msg.content,
                    injected.as_ref().map(|target| target.preamble),
                )
            } else {
                msg.content.as_str()
            };
            if stripped.len() == msg.content.len() {
                replayed.push(ConversationMessage::Chat(msg.clone()));
            } else {
                let mut msg = msg.clone();
                msg.content = stripped.to_string();
                replayed.push(ConversationMessage::Chat(msg));
            }
        }
        replayed
    }

    pub(crate) fn replay_loop_messages_for_retention(
        loop_messages: &[ChatMessage],
    ) -> Vec<ConversationMessage> {
        Self::replay_loop_messages(loop_messages, None)
    }

    pub(crate) fn replay_loop_messages_with_memory(
        loop_messages: &[ChatMessage],
        preamble: &str,
        index: usize,
    ) -> Vec<ConversationMessage> {
        Self::replay_loop_messages(
            loop_messages,
            Some(MemoryPreambleTarget { preamble, index }),
        )
    }

    pub async fn turn(&mut self, user_message: &str) -> Result<String> {
        if user_message.trim().is_empty() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "reason": "empty_user_message",
                        "entry_point": "Agent::turn",
                        "raw_len": user_message.len(),
                    })),
                "Refusing blank user turn (would emit timestamp-only message and risk prompt-template bleed-through)"
            );
            return Err(anyhow::Error::msg(
                "empty user message: refusing to dispatch a blank turn",
            ));
        }

        self.ensure_system_prompt()?;

        // Pin one config generation for this whole turn BEFORE resolving a
        // route, so the provider this turn may rebuild and the limits it
        // reports come from the same generation.
        self.sync_config_generation();

        let pacing = self.turn_pacing();
        let repetition_guard =
            std::sync::Mutex::new(super::turn::repetition::RepetitionGuard::default());

        let ResolvedTurnRoute {
            dispatch_model: effective_model,
            selected_route,
            allowed_provider_refs: attempt_allowlist,
            provider: routed_provider,
        } = self.resolve_turn_route(user_message)?;
        let context_limits =
            self.context_limits_for_route(&selected_route.provider_name, &selected_route.model);

        let turn_id = Self::new_turn_id();
        // This frame owns the turn id and any model-switch rounds, so it
        // backstops the turn's elicitation hint record on every exit.
        let _hint_scope = crate::agent::loop_::TurnHintScope::new(&turn_id);
        let turn_observer = Arc::clone(&self.observer);
        let mut guard = crate::observability::AgentTurnGuard::start(
            turn_observer.as_ref(),
            selected_route.provider_name.clone(),
            selected_route.model.clone(),
            Some(self.channel_name.clone()),
            self.observer_agent_alias(),
            Some(turn_id.clone()),
        );

        // Memory context is injected once in the engine, keyed on the
        // ingress origin (agent::memory_inject).
        if self.auto_save {
            let store_start = std::time::Instant::now();
            let store_result = self
                .memory
                .store(
                    "user_msg",
                    user_message,
                    MemoryCategory::Conversation,
                    self.memory_session_id.as_deref(),
                )
                .await;
            self.observer.record_event(&ObserverEvent::MemoryStore {
                category: MemoryCategory::Conversation.to_string(),
                backend: self.memory.name().to_string(),
                duration: store_start.elapsed(),
                success: store_result.is_ok(),
                channel: Some(self.channel_name.clone()),
                agent_alias: self.observer_agent_alias(),
                turn_id: Some(turn_id.clone()),
            });
        }

        let enriched = self.enrich_user_message(user_message);

        self.history
            .push(ConversationMessage::Chat(ChatMessage::user(enriched)));

        let active_dispatcher = {
            let base_provider_messages = self.tool_dispatcher.to_provider_messages(&self.history);
            let resolved = zeroclaw_providers::reliable::scope_provider_attempt_allowlist(
                attempt_allowlist.clone(),
                async {
                    let (vision_provider_box, _degrade_strip_images) =
                        crate::agent::turn::vision_route::resolve_vision_provider_with_allowed_refs(
                            self.full_config(),
                            routed_provider.as_deref().unwrap_or(self.model_provider.as_ref()),
                            &base_provider_messages,
                            &self.multimodal_config,
                            &selected_route.provider_name,
                            &selected_route.model,
                            &effective_model,
                            Some(self.security.as_ref()),
                            self.vision_provider_source(),
                            attempt_allowlist.as_deref(),
                        )
                        .await?;
                    let (active_provider, active_model): (&dyn ModelProvider, &str) =
                        vision_provider_box.as_ref().map_or(
                            (
                                routed_provider
                                    .as_deref()
                                    .unwrap_or(self.model_provider.as_ref()),
                                effective_model.as_str(),
                            ),
                            |resolved| (resolved.provider.as_ref(), resolved.model.as_str()),
                        );
                    Ok::<_, anyhow::Error>(tool_dispatcher_for_provider(
                        &self.config,
                        active_provider,
                        active_model,
                    ))
                },
            )
            .await;
            match resolved {
                Ok(dispatcher) => dispatcher,
                Err(error) => {
                    let _ = self.trim_history(Some(&turn_id));
                    return Err(error);
                }
            }
        };

        if let Err(error) = self.rebuild_system_prompt_for_dispatcher(active_dispatcher.as_ref()) {
            let _ = self.trim_history(Some(&turn_id));
            return Err(error);
        }
        let tool_protocol_prompts = match self.tool_protocol_prompts() {
            Ok(prompts) => prompts,
            Err(error) => {
                let _ = self.trim_history(Some(&turn_id));
                return Err(error);
            }
        };

        let provider_messages = active_dispatcher.to_provider_messages(&self.history);
        let cache_key = self.response_cache_key_for_messages(
            &provider_messages,
            &effective_model,
            routed_provider
                .as_deref()
                .map(|provider| (selected_route.provider_name.as_str(), provider)),
        );

        if let (Some(cache), Some(key)) = (&self.response_cache, &cache_key) {
            if let Ok(Some(cached)) = cache.get(key) {
                self.observer.record_event(&ObserverEvent::CacheHit {
                    cache_type: "response".into(),
                    tokens_saved: 0,
                });
                self.history
                    .push(ConversationMessage::Chat(ChatMessage::assistant(
                        cached.clone(),
                    )));
                let _ = self.trim_history(Some(&turn_id));
                return Ok(cached);
            }
            self.observer.record_event(&ObserverEvent::CacheMiss {
                cache_type: "response".into(),
            });
        }

        // Split provider_messages: loop_history gets past turns only, while
        // loop_new_messages carries the canonical current turn for replay.
        // Request hooks mutate only the per-iteration provider snapshot.
        let split_idx = provider_messages
            .iter()
            .rposition(|m| m.role == "user")
            .unwrap_or(provider_messages.len());
        let mut loop_history = provider_messages[..split_idx].to_vec();
        let original_loop_history_len = loop_history.len();
        let original_loop_history_crumb = self.history_has_trim_breadcrumb;
        // Seed raw-transcript crumb provenance from the structured history's
        // owner-tracked state (the conversion preserves the crumb position).
        let mut loop_history_crumb_present = self.history_has_trim_breadcrumb;
        let mut loop_injected_memory_preamble: Option<super::turn::MemoryPreamble> = None;
        let mut loop_new_messages: Vec<ChatMessage> = provider_messages[split_idx..].to_vec();
        let knobs = crate::agent::loop_::LoopKnobs {
            dedup_enabled: false,
            max_iteration_behavior: crate::agent::loop_::MaxIterationBehavior::ErrorAtCap,
            detect_protocol_without_tools: false,
            draft_reasoning: zeroclaw_config::schema::StreamReasoningMode::Status,
            provider_attempt_allowlist: attempt_allowlist.clone(),
            yield_to_steering: false,
            summary_compaction: crate::agent::loop_::SummaryCompaction::from_config(
                &self.config.resolved.context_compression,
            ),
        };

        // Keep the loop call as a plain `.await` on this task. Caller-scoped
        // task-locals (session key, cost tracking, tool choice / thinking
        // overrides) silently vanish across a spawn.
        let cost_context = self.tool_loop_cost_tracking_context();
        let receipt_scope = crate::agent::tool_receipts::ReceiptScope::from_config(
            &self.config.resolved.tool_receipts,
        );
        let agent_alias_for_loop = self.observer_agent_alias();
        let sop_memory_owner = self.sop_step_memory_owner();
        let execution_tree_budget =
            ExecutionTreeBudget::from_limit(self.config.resolved.max_execution_tree_iterations);
        let turn_loop = crate::agent::loop_::TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
            Some(cost_context.clone()),
            crate::agent::tool_receipts::scope_receipts(
                receipt_scope.clone(),
                Box::pin(super::turn::run_tool_call_loop_with_guard(
                    crate::agent::loop_::ToolLoop {
                        exec: crate::agent::loop_::ResolvedAgentExecution::resolve(
                            crate::agent::loop_::ResolvedModelAccess {
                                model_provider: routed_provider
                                    .as_deref()
                                    .unwrap_or(self.model_provider.as_ref()),
                                provider_name: &selected_route.provider_name,
                                model: &selected_route.model,
                                dispatch_model: &effective_model,
                                temperature: self.temperature,
                            },
                            crate::agent::loop_::ResolvedIo {
                                tools_registry: &self.tools,
                                observer: self.observer.as_ref(),
                                silent: false,
                                approval: self.approval_manager.as_deref(),
                                multimodal_config: &self.multimodal_config,
                                // Inlined `full_config()` (per-field borrow) so it coexists with
                                // the `&mut self.image_cache` in this same ToolLoop expression.
                                config: self
                                    .provider_switch_config
                                    .as_ref()
                                    .and_then(|c| c.config.as_deref()),
                                hooks: self.hook_runner.as_deref(),
                                activated_tools: self.activated_tools.as_ref(),
                                model_switch_callback: None,
                                receipt_generator: receipt_scope
                                    .as_ref()
                                    .map(crate::agent::tool_receipts::ReceiptScope::generator),
                                security: Some(self.security.as_ref()),
                            },
                            crate::agent::loop_::ResolvedRuntimeKnobs {
                                max_tool_iterations: self.config.resolved.max_tool_iterations,
                                excluded_tools: &[],
                                dedup_exempt_tools: &self.config.resolved.tool_call_dedup_exempt,
                                pacing: &pacing,
                                strict_tool_parsing: self.config.resolved.strict_tool_parsing,
                                parallel_tools: self.config.resolved.parallel_tools,
                                max_tool_result_chars: self.config.resolved.max_tool_result_chars,
                                keep_tool_context_turns: self
                                    .config
                                    .resolved
                                    .keep_tool_context_turns,
                                context_limits,
                                context_limits_resolver: self.context_limits_resolver.clone(),
                                knobs: &knobs,
                            },
                        ),
                        history: &mut loop_history,
                        history_has_trim_breadcrumb: &mut loop_history_crumb_present,
                        injected_memory_preamble: &mut loop_injected_memory_preamble,
                        channel_name: &self.channel_name,
                        channel_reply_target: None,
                        cancellation_token: None,
                        on_delta: None,
                        shared_budget: execution_tree_budget.clone(),
                        channel: None,
                        collected_receipts: receipt_scope
                            .as_ref()
                            .map(crate::agent::tool_receipts::ReceiptScope::collector),
                        event_tx: None,
                        steering: None,
                        new_messages_out: Some(&mut loop_new_messages),
                        image_cache: Some(crate::agent::turn::ToolLoopImageState {
                            cache: &mut self.image_cache,
                            provider_state: &mut self.provider_image_state,
                        }),
                        // Direct embedded Agent::turn call; source/transport/
                        // trust stay placeholders, not yet stamped at the edge.
                        memory: Some(crate::agent::memory_inject::TurnMemory {
                            handle: self.memory.as_ref(),
                            query: user_message.to_string(),
                            sessions: vec![self.memory_session_id.clone()],
                            suppress: false,
                            cfg: self.memory_inject_cfg,
                        }),
                        ingress: zeroclaw_api::ingress::IngressContext::agent_direct(),
                        agent_alias: agent_alias_for_loop.as_deref(),
                        parent_agent_alias: None,
                        turn_id: &turn_id,
                        // Non-streamed `Agent::turn` returns text, not a
                        // terminal `StreamedTurnSuccess`, so it publishes no
                        // route snapshot.
                        served_route_sink: None,
                        // Live-daemon SOP path: re-assemble a nested step's agent
                        // when it delegates elsewhere. Snapshot config and the
                        // optional live policy handle survive via
                        // `provider_switch_config`; test builders without that
                        // context fail closed instead of inheriting this turn.
                        capability_binding: self.supplied_capabilities.as_ref(),
                        sop_reassembly: self.provider_switch_config.as_ref().and_then(|c| {
                            let memory_owner = sop_memory_owner.clone()?;
                            c.config.as_deref().map(|config| {
                                crate::agent::turn::SopStepReassembly {
                                    config,
                                    live_config: c.live_config.clone(),
                                    memory_owner,
                                    capabilities: self.supplied_capabilities.as_ref(),
                                }
                            })
                        }),
                    },
                    Some(&repetition_guard),
                )),
            ),
        );
        // Context-window recovery can change the provider-visible transcript
        // without changing provider/model identity. Capture that fact
        // independently from final-response fallback attribution. Box before
        // entering either task-local scope: boxing inside a nested async block
        // still captures the large turn-loop future on the worker stack.
        let turn_loop = Box::pin(turn_loop);
        let (
            loop_result,
            turn_provider_recovery,
            turn_provider_context_truncated,
            turn_safeguard_fallback,
        ) = zeroclaw_providers::scope_safeguard_fallback(async {
            let (result, recovery, context_truncated) =
                zeroclaw_providers::reliable::scope_provider_attempt_allowlist(
                    attempt_allowlist.clone(),
                    zeroclaw_providers::reliable::scope_provider_fallback(async {
                        let result = crate::agent::turn::scope_tool_protocol_prompts(
                            Arc::clone(&tool_protocol_prompts),
                            turn_loop,
                        )
                        .await;
                        (
                            result,
                            zeroclaw_providers::reliable::take_last_provider_fallback(),
                            zeroclaw_providers::reliable::take_last_provider_context_truncation(),
                        )
                    }),
                )
                .await;
            (
                result,
                recovery,
                context_truncated,
                zeroclaw_providers::take_last_safeguard_fallback(),
            )
        })
        .await;

        // Feed the accumulated per-call usage into the AgentEnd guard before
        // any return below drops it — including the error path, which must
        // still report usage from calls that succeeded earlier in the turn.
        let usage = cost_context.snapshot_turn_usage();
        if usage.input_tokens > 0 || usage.output_tokens > 0 {
            guard.set_usage(
                Some(zeroclaw_api::observability_traits::TurnTokenUsage {
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                }),
                None,
            );
        }
        // Write back any token-budget trim that happened inside the loop to
        // durable history. `loop_history` is the TurnState's history which
        // after `sync_pending` already contains the canonical current turn
        // (user+assistant...), so `loop_history.len()` includes both the
        // prefix and the canonical. To detect a trim we must compare only
        // the prefix part, not the full length which always grows via
        // `sync_pending` and tool appends.
        let new_prefix_len = loop_history.len().saturating_sub(loop_new_messages.len());
        let history_trimmed_in_loop = new_prefix_len != original_loop_history_len
            || loop_history_crumb_present != original_loop_history_crumb;
        if history_trimmed_in_loop {
            // The loop's history is already the authoritative full transcript
            // (trimmed prefix + canonical). It already contains the user and
            // assistant messages, so we can replay it directly without
            // appending `loop_new_messages` a second time — doing so duplicated
            // the current turn (5 messages instead of 3).
            //
            // This is the mutated history buffer, the only one that can
            // carry the injected preamble: the current turn's user message
            // opens the canonical tail, which starts at `new_prefix_len`.
            // The positional confirmation inside replay still verifies the
            // message before stripping it.
            let injected =
                loop_injected_memory_preamble
                    .as_ref()
                    .map(|target| MemoryPreambleTarget {
                        preamble: &target.preamble,
                        index: target.index,
                    });
            self.history.clear();
            self.history
                .extend(Self::replay_loop_messages(&loop_history, injected));
            self.history_has_trim_breadcrumb = loop_history_crumb_present;
            self.history_trim_generation = self.history_trim_generation.wrapping_add(1);
        } else {
            // No trim: the loop did not change the prefix. Pop the pre-loop
            // enriched user message and replay the canonical (which may be the
            // request-enriched form, not the raw `enriched` we pushed).
            // `loop_new_messages` is a pre-injection clone the loop's memory
            // injection never touches (it mutates `loop_history` in place,
            // and only ever pushes to this buffer, never replaces it), so
            // no strip target is passed: an uninjected clone must replay
            // byte-for-byte even when the user's original text starts with
            // the recorded preamble.
            self.history.pop();
            for replayed in Self::replay_loop_messages(&loop_new_messages, None) {
                self.history.push(replayed);
            }
        }
        let response = match loop_result {
            Ok(response) => response,
            Err(error) => {
                let _ = self.trim_history(Some(&turn_id));
                return Err(error);
            }
        };

        let response = self.append_receipts_block(response, receipt_scope.as_ref());
        // The ordinary recovery leg is rendered first so the route reads in
        // order: an ordinary provider fallback, then any safeguard switch the
        // accepted attempt itself went through.
        let response = Self::format_model_fallback_notice(
            response,
            zeroclaw_providers::visible_provider_fallback(
                turn_provider_recovery.as_ref(),
                turn_safeguard_fallback.as_ref(),
            ),
        );
        let response = crate::agent::append_safeguard_fallback_notice(
            response,
            turn_safeguard_fallback.as_ref(),
        );

        // Store in the response cache only when the turn was a single
        // tool-free exchange (exactly one assistant message), mirroring the
        // old "no tool calls" put condition.
        if let (Some(cache), Some(key)) = (&self.response_cache, &cache_key)
            && turn_provider_recovery.is_none()
            && turn_safeguard_fallback.is_none()
            && !turn_provider_context_truncated
            && loop_new_messages.len() == 2
            && loop_new_messages
                .last()
                .is_some_and(|m| m.role == "assistant")
        {
            #[allow(clippy::cast_possible_truncation)]
            let _ = cache.put(key, &effective_model, &response, usage.output_tokens as u32);
        }

        let _ = self.trim_history(Some(&turn_id));

        Ok(response)
    }

    pub async fn turn_streamed(
        &mut self,
        user_message: &str,
        event_tx: tokio::sync::mpsc::Sender<TurnEvent>,
        cancel_token: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<(String, Vec<ConversationMessage>)> {
        // See `Agent::turn` for the rationale. Same guard: blank input would
        // push a timestamp-only user message into history and the model would
        // narrate the trailing prompt-template sentinel instead of replying.
        if user_message.trim().is_empty() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "reason": "empty_user_message",
                        "entry_point": "Agent::turn_streamed",
                        "raw_len": user_message.len(),
                    })),
                "Refusing blank user turn (would emit timestamp-only message and risk prompt-template bleed-through)"
            );
            return Err(anyhow::Error::msg(
                "empty user message: refusing to dispatch a blank turn",
            ));
        }

        let display_event_tx = event_tx.clone();
        let StreamedTurnSuccess {
            response: raw_response,
            new_messages,
            safeguard_fallback,
            ..
        } = self
            .turn_streamed_with_steering_state(user_message, event_tx, cancel_token, None)
            .await
            .map_err(|err| err.error)?;
        let response = crate::agent::append_safeguard_fallback_notice(
            raw_response.clone(),
            safeguard_fallback.as_ref(),
        );
        if safeguard_fallback.is_some()
            && let Some(delta) = response.strip_prefix(&raw_response)
        {
            let _ = display_event_tx
                .send(TurnEvent::Chunk {
                    delta: delta.to_string(),
                })
                .await;
        }
        Ok((response, new_messages))
    }

    /// Run one streamed turn that can take steering messages mid-turn.
    ///
    /// The steering receiver is closed on every exit: success, error,
    /// cancellation, a response-cache hit, and the returned future being
    /// dropped. The caller usually lends the receiver (`&mut`) and keeps it
    /// alive after the turn, so without the close a late `try_send` would
    /// get `Ok` and the message would never be read. Closed, the sender sees
    /// `Closed` and can send the text as an ordinary prompt instead.
    pub async fn turn_streamed_with_steering_state(
        &mut self,
        user_message: &str,
        event_tx: tokio::sync::mpsc::Sender<TurnEvent>,
        cancel_token: Option<tokio_util::sync::CancellationToken>,
        steering_rx: Option<&mut tokio::sync::mpsc::Receiver<crate::agent::SteeringInput>>,
    ) -> std::result::Result<StreamedTurnSuccess, StreamedTurnError> {
        let mut steering = CloseSteeringOnExit(steering_rx);
        zeroclaw_providers::multimodal::scope_ephemeral_images(Box::pin(
            self.turn_streamed_with_steering_body(
                user_message,
                event_tx,
                cancel_token,
                steering.0.as_deref_mut(),
            ),
        ))
        .await
    }

    /// Body of [`Self::turn_streamed_with_steering_state`]. The successful
    /// finish closes the receiver itself before its last drain; every other
    /// exit relies on the wrapper's guard.
    async fn turn_streamed_with_steering_body(
        &mut self,
        user_message: &str,
        event_tx: tokio::sync::mpsc::Sender<TurnEvent>,
        cancel_token: Option<tokio_util::sync::CancellationToken>,
        mut steering_rx: Option<&mut tokio::sync::mpsc::Receiver<crate::agent::SteeringInput>>,
    ) -> std::result::Result<StreamedTurnSuccess, StreamedTurnError> {
        // See `Agent::turn` for the rationale. Same guard: blank input would
        // push a timestamp-only user message into history and the model would
        // narrate the trailing prompt-template sentinel instead of replying.
        if user_message.trim().is_empty() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "reason": "empty_user_message",
                        "entry_point": "Agent::turn_streamed_with_steering_state",
                        "raw_len": user_message.len(),
                    })),
                "Refusing blank user turn (would emit timestamp-only message and risk prompt-template bleed-through)"
            );
            return Err(StreamedTurnError {
                error: anyhow::Error::msg("empty user message: refusing to dispatch a blank turn"),
                committed_response: String::new(),
                new_messages: Vec::new(),
            });
        }

        #[cfg(any(test, feature = "test-util"))]
        if let Some(pause) = self.turn_entry_pause.clone() {
            pause.wait().await;
        }

        // ── Preamble (identical to turn) ───────────────────────────────
        self.ensure_system_prompt()
            .map_err(|error| StreamedTurnError {
                error,
                committed_response: String::new(),
                new_messages: Vec::new(),
            })?;

        let mut new_msgs: Vec<ConversationMessage> = Vec::new();
        // Pin one config generation for this whole turn BEFORE resolving a
        // route, so a mid-turn `model_switch` rebuilds the provider from the
        // same generation the limits below are resolved from.
        self.sync_config_generation();
        let pacing = self.turn_pacing();
        let repetition_guard =
            std::sync::Mutex::new(super::turn::repetition::RepetitionGuard::default());
        // `effective_model` is `mut` so a `model_switch` requested mid-turn
        // (handled in the round loop's `ModelSwitchRequested` arm via
        // `try_apply_model_switch`) can rebind it for later rounds
        let ResolvedTurnRoute {
            dispatch_model: mut effective_model,
            mut selected_route,
            allowed_provider_refs: attempt_allowlist,
            provider: mut routed_provider,
        } = self
            .resolve_turn_route(user_message)
            .map_err(|error| StreamedTurnError {
                error,
                committed_response: String::new(),
                new_messages: Vec::new(),
            })?;
        let turn_id = Self::new_turn_id();
        // This frame owns the turn id and the model-switch round loop, so it
        // backstops the turn's elicitation hint record on every exit — a
        // switch round that fails to rebuild its provider included.
        let _hint_scope = crate::agent::loop_::TurnHintScope::new(&turn_id);
        let mut committed_response = String::new();
        // Requested-vs-served divergence for THIS turn. Source of truth is the
        // task-local record inside `zeroclaw_providers::reliable`, consumed
        // once per round below; this is a per-turn transient resolved at
        // use-time, never stored on the agent.
        let mut turn_provider_recovery: Option<zeroclaw_providers::reliable::ProviderFallbackInfo>;
        let mut turn_safeguard_fallback: Option<zeroclaw_providers::SafeguardFallbackNotice>;
        let mut turn_provider_context_truncated = false;
        let turn_observer = Arc::clone(&self.observer);
        let mut guard = crate::observability::AgentTurnGuard::start(
            turn_observer.as_ref(),
            selected_route.provider_name.clone(),
            selected_route.model.clone(),
            Some(self.channel_name.clone()),
            self.observer_agent_alias(),
            Some(turn_id.clone()),
        );
        self.append_streamed_user_message_to_history(user_message, &mut new_msgs, &turn_id)
            .await;

        let active_dispatcher = {
            let base_provider_messages = self.tool_dispatcher.to_provider_messages(&self.history);
            let resolved = zeroclaw_providers::reliable::scope_provider_attempt_allowlist(
                attempt_allowlist.clone(),
                async {
                    let (vision_provider_box, _degrade_strip_images) =
                        crate::agent::turn::vision_route::resolve_vision_provider_with_allowed_refs(
                            self.full_config(),
                            routed_provider.as_deref().unwrap_or(self.model_provider.as_ref()),
                            &base_provider_messages,
                            &self.multimodal_config,
                            &selected_route.provider_name,
                            &selected_route.model,
                            &effective_model,
                            Some(self.security.as_ref()),
                            self.vision_provider_source(),
                            attempt_allowlist.as_deref(),
                        )
                        .await?;
                    let (active_provider, active_model): (&dyn ModelProvider, &str) =
                        vision_provider_box.as_ref().map_or(
                            (
                                routed_provider
                                    .as_deref()
                                    .unwrap_or(self.model_provider.as_ref()),
                                effective_model.as_str(),
                            ),
                            |resolved| (resolved.provider.as_ref(), resolved.model.as_str()),
                        );
                    Ok::<_, anyhow::Error>(tool_dispatcher_for_provider(
                        &self.config,
                        active_provider,
                        active_model,
                    ))
                },
            )
            .await;
            match resolved {
                Ok(dispatcher) => dispatcher,
                Err(error) => {
                    let notice = self.trim_history(Some(&turn_id));
                    forward_history_trim_notice(&event_tx, notice).await;
                    return Err(StreamedTurnError {
                        error,
                        committed_response: String::new(),
                        new_messages: new_msgs,
                    });
                }
            }
        };

        if let Err(error) = self.rebuild_system_prompt_for_dispatcher(active_dispatcher.as_ref()) {
            let notice = self.trim_history(Some(&turn_id));
            forward_history_trim_notice(&event_tx, notice).await;
            return Err(StreamedTurnError {
                error,
                committed_response: String::new(),
                new_messages: new_msgs,
            });
        }
        let mut tool_protocol_prompts = match self.tool_protocol_prompts() {
            Ok(prompts) => prompts,
            Err(error) => {
                let notice = self.trim_history(Some(&turn_id));
                forward_history_trim_notice(&event_tx, notice).await;
                return Err(StreamedTurnError {
                    error,
                    committed_response: String::new(),
                    new_messages: new_msgs,
                });
            }
        };

        let provider_messages = active_dispatcher.to_provider_messages(&self.history);
        let cache_key = self.response_cache_key_for_messages(
            &provider_messages,
            &effective_model,
            routed_provider
                .as_deref()
                .map(|provider| (selected_route.provider_name.as_str(), provider)),
        );

        if let (Some(cache), Some(key)) = (&self.response_cache, &cache_key) {
            if let Ok(Some(cached)) = cache.get(key) {
                self.observer.record_event(&ObserverEvent::CacheHit {
                    cache_type: "response".into(),
                    tokens_saved: 0,
                });
                let cached_msg = ConversationMessage::Chat(ChatMessage::assistant(cached.clone()));
                new_msgs.push(cached_msg.clone());
                self.history.push(cached_msg);
                let notice = self.trim_history(Some(&turn_id));
                forward_history_trim_notice(&event_tx, notice).await;
                self.observer.record_event(&ObserverEvent::TurnComplete);
                committed_response.push_str(&cached);
                return Ok(StreamedTurnSuccess {
                    response: committed_response,
                    new_messages: new_msgs,
                    provider_name: selected_route.provider_name.clone(),
                    model: selected_route.model.clone(),
                    // Cache hit: no LLM call was served, so there is no
                    // per-call route snapshot. The gateway falls back to
                    // resolving limits from the selected route.
                    final_context_limits: None,
                    safeguard_fallback: None,
                });
            }
            self.observer.record_event(&ObserverEvent::CacheMiss {
                cache_type: "response".into(),
            });
        }

        // Split provider_messages: loop_history gets past turns, while
        // user_msg_for_loop seeds round 0's canonical replay buffer. Request
        // hooks mutate only the per-iteration provider snapshot.
        let split_idx = provider_messages
            .iter()
            .rposition(|m| m.role == "user")
            .unwrap_or(provider_messages.len());
        let mut loop_history = provider_messages[..split_idx].to_vec();
        let mut streamed_original_loop_history_len = loop_history.len();
        let mut streamed_original_crumb = self.history_has_trim_breadcrumb;
        // Seed raw-transcript crumb provenance from the structured history's
        // owner-tracked state (the conversion preserves the crumb position).
        let mut loop_history_crumb_present = self.history_has_trim_breadcrumb;
        let mut loop_injected_memory_preamble: Option<super::turn::MemoryPreamble> = None;
        let user_msg_for_loop: Vec<ChatMessage> = provider_messages[split_idx..].to_vec();
        // Track total canonical ChatMessage length so prefix detection is not
        // confused by `sync_pending` which always grows `loop_history` via the
        // canonical. After each round, prefix_len = loop_history.len() - total_canonical_len.
        let mut total_canonical_len = 0usize;
        let approval_bridge: Option<Box<dyn zeroclaw_api::channel::Channel>> =
            self.channel_handles.ask_user.as_ref().map(|handles| {
                Box::new(crate::agent::approval_bridge::AskUserApprovalBridge::new(
                    Arc::clone(handles),
                    self.approval_route.clone(),
                )) as Box<dyn zeroclaw_api::channel::Channel>
            });

        let mut knobs = crate::agent::loop_::LoopKnobs {
            dedup_enabled: false,
            max_iteration_behavior: crate::agent::loop_::MaxIterationBehavior::GracefulSummary,
            detect_protocol_without_tools: false,
            draft_reasoning: zeroclaw_config::schema::StreamReasoningMode::Status,
            provider_attempt_allowlist: attempt_allowlist.clone(),
            // This wrapper judges and writes steering itself; the loop only
            // stops after a tool round when a message is waiting.
            yield_to_steering: true,
            summary_compaction: crate::agent::loop_::SummaryCompaction::from_config(
                &self.config.resolved.context_compression,
            ),
        };

        let cost_context = self.tool_loop_cost_tracking_context();
        let agent_alias_for_loop = self.observer_agent_alias();

        // Built once per turn so the HMAC key is stable across steering rounds
        // and the same collector accumulates every round's receipts. `None`
        // when receipts are disabled, gated by the one shared seam.
        let receipt_scope = crate::agent::tool_receipts::ReceiptScope::from_config(
            &self.config.resolved.tool_receipts,
        );
        let execution_tree_budget =
            ExecutionTreeBudget::from_limit(self.config.resolved.max_execution_tree_iterations);

        // ── Round loop: one tool-call-loop run per steering round ──────────
        // Sink the loop writes the final serving route into each round, so the
        // terminal `StreamedTurnSuccess` carries the route/limits that actually
        // served the last call — including a per-call vision switch — even when
        // the provider returned no usage. Carried across rounds; the last write
        // wins.
        let served_route_sink: crate::agent::loop_::ServedRouteSink =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        // Steering prepared and judged at the end of a round, consumed at the
        // top of the next with no await in between.
        let mut steered_continuation: Option<Vec<ChatMessage>> = None;
        // Provider-reported usage handed over by a run that yielded to
        // steering, so the resumed run keeps the same token calibration.
        let mut carried_reported_usage: Option<crate::agent::turn::ReportedRequestUsage> = None;
        for round in 0..self.config.resolved.max_tool_iterations {
            knobs.provider_attempt_allowlist = attempt_allowlist.clone();
            // Early exit if the caller cancelled this turn (e.g. user abort)
            if cancel_token
                .as_ref()
                .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
            {
                let marker = crate::i18n::get_required_cli_string("turn-interrupted-by-user");
                let interruption =
                    ConversationMessage::Chat(ChatMessage::assistant(marker.clone()));
                new_msgs.push(interruption.clone());
                self.history.push(interruption);
                committed_response.push_str(&marker);
                let mut notice = self.trim_history(Some(&turn_id));
                if let Some(notice) = notice.as_mut() {
                    Self::strip_interruption_marker_from(
                        &mut notice.retained_context.retained_messages,
                    );
                }
                forward_history_trim_notice(&event_tx, notice).await;
                return Err(StreamedTurnError {
                    error: crate::agent::loop_::ToolLoopCancelled.into(),
                    committed_response,
                    new_messages: new_msgs,
                });
            }

            let mut round_added: Vec<ChatMessage> = if round == 0 {
                user_msg_for_loop.clone()
            } else {
                Vec::new()
            };

            // Steering drain: each admitted mid-turn message becomes its own
            // enriched user turn in both transcripts before the next round.
            // A round started by steering consumes what the previous round
            // prepared and judged, with no await since. Any other round
            // prepares what is pending now and judges it after the writes
            // that preparation awaited.
            let steering_messages = match steered_continuation.take() {
                Some(prepared) => prepared,
                None => {
                    let pending = self.prepare_steering(&mut steering_rx, &turn_id).await;
                    self.readmit_prepared_steering(pending, &turn_id)
                }
            };
            round_added.extend(steering_messages);
            let initial_ingress_subject = if round == 0 {
                crate::agent::turn::InitialIngressSubject::Original(user_message)
            } else {
                crate::agent::turn::InitialIngressSubject::AlreadyAdmitted
            };
            let sop_memory_owner = self.sop_step_memory_owner();
            let round_loop = crate::agent::loop_::TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                Some(cost_context.clone()),
                crate::agent::tool_receipts::scope_receipts(
                    receipt_scope.clone(),
                    Box::pin(crate::agent::turn::run_tool_call_loop_with_initial_ingress(
                        crate::agent::loop_::ToolLoop {
                            exec: crate::agent::loop_::ResolvedAgentExecution::resolve(
                                crate::agent::loop_::ResolvedModelAccess {
                                    model_provider: routed_provider
                                        .as_deref()
                                        .unwrap_or(self.model_provider.as_ref()),
                                    provider_name: &selected_route.provider_name,
                                    model: &selected_route.model,
                                    dispatch_model: &effective_model,
                                    temperature: self.temperature,
                                },
                                crate::agent::loop_::ResolvedIo {
                                    tools_registry: &self.tools,
                                    observer: self.observer.as_ref(),
                                    silent: true,
                                    approval: self.approval_manager.as_deref(),
                                    multimodal_config: &self.multimodal_config,
                                    // Inlined `full_config()` (per-field borrow) so it coexists with
                                    // the `&mut self.image_cache` in this same ToolLoop expression.
                                    config: self
                                        .provider_switch_config
                                        .as_ref()
                                        .and_then(|c| c.config.as_deref()),
                                    hooks: self.hook_runner.as_deref(),
                                    activated_tools: self.activated_tools.as_ref(),
                                    // `None` here (rather than a shared global) is
                                    // deliberate: `run_tool_call_loop` mints a fresh,
                                    // task-local switch state for this round when it
                                    // sees `None`, so a `model_switch` requested this
                                    // round can never leak into a sibling round or a
                                    // concurrently running turn/agent.
                                    model_switch_callback: None,
                                    receipt_generator: receipt_scope
                                        .as_ref()
                                        .map(crate::agent::tool_receipts::ReceiptScope::generator),
                                    security: Some(self.security.as_ref()),
                                },
                                crate::agent::loop_::ResolvedRuntimeKnobs {
                                    max_tool_iterations: self.config.resolved.max_tool_iterations,
                                    excluded_tools: &[],
                                    dedup_exempt_tools: &self
                                        .config
                                        .resolved
                                        .tool_call_dedup_exempt,
                                    pacing: &pacing,
                                    strict_tool_parsing: self.config.resolved.strict_tool_parsing,
                                    parallel_tools: self.config.resolved.parallel_tools,
                                    max_tool_result_chars: self
                                        .config
                                        .resolved
                                        .max_tool_result_chars,
                                    keep_tool_context_turns: self
                                        .config
                                        .resolved
                                        .keep_tool_context_turns,
                                    // Fallback pair for the loop when no resolver is
                                    // wired; when `context_limits_resolver` is set
                                    // the loop re-resolves per call, so seed with the
                                    // resolver-free config limits instead of invoking
                                    // the resolver a second time here.
                                    context_limits: self.config.resolved.context_limits(),
                                    context_limits_resolver: self.context_limits_resolver.clone(),
                                    knobs: &knobs,
                                },
                            ),
                            history: &mut loop_history,
                            history_has_trim_breadcrumb: &mut loop_history_crumb_present,
                            injected_memory_preamble: &mut loop_injected_memory_preamble,
                            channel_name: &self.channel_name,
                            channel_reply_target: None,
                            cancellation_token: cancel_token.clone(),
                            on_delta: None,
                            shared_budget: execution_tree_budget.clone(),
                            channel: approval_bridge.as_deref(),
                            collected_receipts: receipt_scope
                                .as_ref()
                                .map(crate::agent::tool_receipts::ReceiptScope::collector),
                            event_tx: Some(event_tx.clone()),
                            steering: steering_rx.as_deref_mut(),
                            new_messages_out: Some(&mut round_added),
                            image_cache: Some(crate::agent::turn::ToolLoopImageState {
                                cache: &mut self.image_cache,
                                provider_state: &mut self.provider_image_state,
                            }),
                            // Direct embedded Agent::turn call; source/transport/
                            // trust stay placeholders, not yet stamped at the edge.
                            memory: Some(crate::agent::memory_inject::TurnMemory {
                                handle: self.memory.as_ref(),
                                query: user_message.to_string(),
                                sessions: vec![self.memory_session_id.clone()],
                                suppress: false,
                                cfg: self.memory_inject_cfg,
                            }),
                            ingress: zeroclaw_api::ingress::IngressContext::agent_direct(),
                            agent_alias: agent_alias_for_loop.as_deref(),
                            parent_agent_alias: None,
                            turn_id: &turn_id,
                            served_route_sink: Some(served_route_sink.clone()),
                            // Live-daemon SOP path: re-assemble a nested step's
                            // agent when it delegates elsewhere. Snapshot config
                            // and the optional live policy handle survive via
                            // `provider_switch_config`; test builders without
                            // that context fail closed instead of inheriting it.
                            capability_binding: self.supplied_capabilities.as_ref(),
                            sop_reassembly: self.provider_switch_config.as_ref().and_then(|c| {
                                let memory_owner = sop_memory_owner.clone()?;
                                c.config.as_deref().map(|config| {
                                    crate::agent::turn::SopStepReassembly {
                                        config,
                                        live_config: c.live_config.clone(),
                                        memory_owner,
                                        capabilities: self.supplied_capabilities.as_ref(),
                                    }
                                })
                            }),
                        },
                        initial_ingress_subject,
                        carried_reported_usage.take(),
                        Some(&repetition_guard),
                    )),
                ),
            );
            // Scope the provider-fallback task-local around the round so the
            // resilient wrapper's requested-vs-served record is visible here,
            // then read it immediately. Box before adding the prompt scope so
            // the nested task-locals do not capture the full round future on
            // the worker stack in debug builds.
            let round_loop = Box::pin(round_loop);
            let (loop_result, round_fallback, round_context_truncated, round_safeguard) =
                zeroclaw_providers::scope_safeguard_fallback(async {
                    let (result, fallback, context_truncated) =
                        zeroclaw_providers::reliable::scope_provider_attempt_allowlist(
                            attempt_allowlist.clone(),
                            zeroclaw_providers::reliable::scope_provider_fallback(async {
                                let result = crate::agent::turn::scope_tool_protocol_prompts(
                                    Arc::clone(&tool_protocol_prompts),
                                    round_loop,
                                )
                                .await;
                                (
                                    result,
                                    zeroclaw_providers::reliable::take_last_provider_fallback(),
                                    zeroclaw_providers::reliable::take_last_provider_context_truncation(
                                    ),
                                )
                            }),
                        )
                        .await;
                    (
                        result,
                        fallback,
                        context_truncated,
                        zeroclaw_providers::take_last_safeguard_fallback(),
                    )
                })
                .await;
            // Each accepted round owns the recovery presentation state. A
            // later primary/direct response must clear an earlier fallback,
            // rather than leaving its notice attached to the final answer.
            turn_provider_recovery = round_fallback;
            turn_safeguard_fallback = round_safeguard;
            turn_provider_context_truncated |= round_context_truncated;

            // Feed cumulative usage into the AgentEnd guard before any return
            // below drops it — the error paths must still report usage from
            // calls that succeeded earlier in the turn.
            let usage = cost_context.snapshot_turn_usage();
            if usage.input_tokens > 0 || usage.output_tokens > 0 {
                guard.set_usage(
                    Some(zeroclaw_api::observability_traits::TurnTokenUsage {
                        input_tokens: usage.input_tokens,
                        output_tokens: usage.output_tokens,
                    }),
                    None,
                );
            }

            // round_added now contains the user message for round 0;
            // a single tool-free exchange is [user, assistant].
            let single_text_exchange = round == 0
                && round_added.len() == 2
                && round_added.first().is_some_and(|m| m.role == "user")
                && round_added.last().is_some_and(|m| m.role == "assistant");

            if round == 0 {
                self.history.pop();
                new_msgs.pop();
            }
            // `round_added` is a pre-injection clone the loop's memory
            // injection never touches (it mutates `loop_history` in place,
            // once, before round 0, and only ever pushes to the canonical
            // buffer), so no strip target is passed here either: even the
            // round-0 user message it carries for a single tool-free
            // exchange is the clean clone, and must replay byte-for-byte.
            for replayed in Self::replay_loop_messages(&round_added, None) {
                new_msgs.push(replayed.clone());
                self.history.push(replayed);
            }
            total_canonical_len += round_added.len();
            // Write back durable token-budget trim from loop_history.
            // `loop_history` after this round is [trimmed_prefix + all canonical ChatMessages so far]
            // `total_canonical_len` tracks the ChatMessage length of all canonical so far,
            // so prefix_len = loop_history.len() - total_canonical_len.
            let new_prefix_len = loop_history.len().saturating_sub(total_canonical_len);
            if new_prefix_len != streamed_original_loop_history_len
                || loop_history_crumb_present != streamed_original_crumb
            {
                // The prefix was trimmed (old turns dropped or crumb inserted).
                // Rebuild durable history from the authoritative loop_history
                // which already contains the trimmed prefix + canonical. As
                // above, this is the mutated buffer: the injected message,
                // when retained, opens the canonical tail at `new_prefix_len`.
                let injected =
                    loop_injected_memory_preamble
                        .as_ref()
                        .map(|target| MemoryPreambleTarget {
                            preamble: &target.preamble,
                            index: target.index,
                        });
                self.history.clear();
                self.history
                    .extend(Self::replay_loop_messages(&loop_history, injected));
                self.history_has_trim_breadcrumb = loop_history_crumb_present;
                self.history_trim_generation = self.history_trim_generation.wrapping_add(1);
                streamed_original_loop_history_len = new_prefix_len;
                streamed_original_crumb = loop_history_crumb_present;
            }

            match loop_result {
                Ok(response) => {
                    // Commit-before-drain: this round's assistant output is in
                    // history/new_msgs (replay above) and committed_response
                    // before any steering continuation is folded in.
                    committed_response.push_str(&response);
                    let notice = self.trim_history(Some(&turn_id));
                    forward_history_trim_notice(&event_tx, notice).await;

                    // Spending the root's reserved final slot is terminal for
                    // the whole turn. Steering that arrives during that
                    // tools-free completion cannot start another round on the
                    // already exhausted tree budget.
                    let tree_budget_finalized = execution_tree_budget
                        .as_ref()
                        .is_some_and(|budget| budget.remaining() == 0);
                    let repetition_exhausted = repetition_guard
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .is_exhausted();
                    // Pending steering is prepared here, where it decides
                    // whether another round runs. Each message is judged
                    // before its own memory write and all of them again after
                    // the last write, so a sender revoked during an earlier
                    // message's write is refused, and steering whose senders
                    // were all refused starts no round. The survivors are
                    // consumed at the top of the next round with no await in
                    // between. A cancelled turn prepares nothing: the next
                    // round's top records the interruption if steering is
                    // pending, and no cancelled message is written to memory.
                    if !tree_budget_finalized && !repetition_exhausted {
                        let cancelled = cancel_token
                            .as_ref()
                            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled);
                        if cancelled {
                            if steering_rx.as_deref().is_some_and(|rx| !rx.is_empty()) {
                                continue;
                            }
                        } else {
                            let pending = self.prepare_steering(&mut steering_rx, &turn_id).await;
                            let admitted = self.readmit_prepared_steering(pending, &turn_id);
                            if !admitted.is_empty() {
                                steered_continuation = Some(admitted);
                                continue;
                            }
                            // About to finish. Close first, then drain once
                            // more: a sender whose message landed after the
                            // drain above got `Ok` from `try_send`, and
                            // without this the turn would end and drop it.
                            // Anything that slipped in before the close still
                            // gets its round; a later sender sees `Closed` and
                            // can fall back to an ordinary prompt.
                            if let Some(rx) = steering_rx.as_deref_mut() {
                                rx.close();
                            }
                            let pending = self.prepare_steering(&mut steering_rx, &turn_id).await;
                            let admitted = self.readmit_prepared_steering(pending, &turn_id);
                            if !admitted.is_empty() {
                                steered_continuation = Some(admitted);
                                continue;
                            }
                        }
                    }
                    // Finishing (budget spent, cancelled, or nothing
                    // admitted): close now rather than at the wrapper's guard,
                    // so a sender during the awaits below is already refused.
                    if let Some(rx) = steering_rx.as_deref_mut() {
                        rx.close();
                    }

                    // Cache put only when the turn was a single tool-free
                    // exchange, mirroring the old "no tool calls" condition.
                    if single_text_exchange
                        && turn_provider_recovery.is_none()
                        && turn_safeguard_fallback.is_none()
                        && !turn_provider_context_truncated
                        && let (Some(cache), Some(key)) = (&self.response_cache, &cache_key)
                    {
                        #[allow(clippy::cast_possible_truncation)]
                        let _ =
                            cache.put(key, &effective_model, &response, usage.output_tokens as u32);
                    }

                    self.observer.record_event(&ObserverEvent::TurnComplete);
                    let committed_response =
                        self.append_receipts_block(committed_response, receipt_scope.as_ref());
                    let committed_response = Self::append_model_fallback_notice(
                        committed_response,
                        turn_provider_recovery.as_ref(),
                        turn_safeguard_fallback.as_ref(),
                        &event_tx,
                    )
                    .await;
                    // Prefer the route that actually served the final call
                    // (a per-call vision switch differs from the selected text
                    // route); fall back to the selected route when no call was
                    // served this turn.
                    let served = served_route_sink
                        .lock()
                        .expect("served-route sink lock")
                        .clone();
                    let (final_provider, final_model, final_limits) = match served {
                        Some(route) => {
                            (route.provider_name, route.model, Some(route.context_limits))
                        }
                        None => (
                            selected_route.provider_name.clone(),
                            selected_route.model.clone(),
                            None,
                        ),
                    };
                    return Ok(StreamedTurnSuccess {
                        response: committed_response,
                        new_messages: new_msgs,
                        provider_name: final_provider,
                        model: final_model,
                        final_context_limits: final_limits,
                        safeguard_fallback: turn_safeguard_fallback,
                    });
                }
                Err(error)
                    if error
                        .downcast_ref::<crate::agent::turn::SteeringPending>()
                        .is_some() =>
                {
                    // The loop stopped after a tool round because steering is
                    // waiting. The round's messages are replayed above; commit
                    // its text, then judge the steering exactly as at the end
                    // of a round, so it reaches the model at the next step
                    // instead of after the final answer. A cancelled turn
                    // prepares nothing; the next round's top records the
                    // interruption.
                    if let Ok(pending) = error.downcast::<crate::agent::turn::SteeringPending>() {
                        committed_response.push_str(&pending.display_text);
                        carried_reported_usage = pending.reported_usage;
                    }
                    let notice = self.trim_history(Some(&turn_id));
                    forward_history_trim_notice(&event_tx, notice).await;
                    let cancelled = cancel_token
                        .as_ref()
                        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled);
                    if !cancelled {
                        let pending = self.prepare_steering(&mut steering_rx, &turn_id).await;
                        let admitted = self.readmit_prepared_steering(pending, &turn_id);
                        if !admitted.is_empty() {
                            steered_continuation = Some(admitted);
                        }
                    }
                    continue;
                }
                Err(error) => {
                    // Model switch requested mid-turn: the unified loop
                    // signals a pending `model_switch` by returning
                    // `ModelSwitchRequested`. The
                    // round's tool call + result are already replayed into
                    // history/new_msgs above; rebuild the provider from the
                    // captured `ProviderSwitchConfig` and continue the round
                    // loop so the next provider call uses the switched
                    // provider/model. A failed rebuild (no switch config / build
                    // error) falls through to the normal error handling below.
                    if let Some((new_model_provider, new_model)) =
                        crate::agent::loop_::is_model_switch_requested(&error)
                        && let Some(new_effective_model) = self.try_apply_model_switch(
                            &effective_model,
                            routed_provider
                                .as_ref()
                                .map(|_| selected_route.provider_name.as_str()),
                            new_model_provider,
                            new_model,
                        )
                    {
                        // Rebuild the per-turn protocol prompts too: a capped
                        // native request is built from them, so keeping the
                        // turn-start pair would send the pre-switch model
                        // label and workspace instructions.
                        let refreshed = self
                            .rebuild_streamed_system_prompt_for_active_provider(&mut loop_history)
                            .and_then(|()| self.tool_protocol_prompts());
                        match refreshed {
                            Ok(prompts) => tool_protocol_prompts = prompts,
                            Err(error) => {
                                let notice = self.trim_history(Some(&turn_id));
                                forward_history_trim_notice(&event_tx, notice).await;
                                return Err(StreamedTurnError {
                                    error,
                                    committed_response,
                                    new_messages: new_msgs,
                                });
                            }
                        }
                        let notice = self.trim_history(Some(&turn_id));
                        forward_history_trim_notice(&event_tx, notice).await;
                        // Later rounds use the newly installed session provider.
                        routed_provider = None;
                        effective_model = new_effective_model;
                        selected_route = self.model_route_resolver.resolve(&effective_model);
                        continue;
                    }
                    // Rebuild the committed text from the failed round's plain
                    // assistant output (e.g. a persisted stream partial) when
                    // no prior round committed anything.
                    if committed_response.is_empty() {
                        for replayed in Self::replay_loop_messages(&round_added, None) {
                            if let ConversationMessage::Chat(message) = &replayed
                                && message.role == "assistant"
                            {
                                committed_response.push_str(&message.content);
                            }
                        }
                    }
                    let error = if crate::agent::loop_::is_tool_loop_cancelled(&error) {
                        // When the cancel arrived after event-visible
                        // streamed text, the error itself carries the
                        // partial the loop persisted (replayed into
                        // history/new_msgs above, and into
                        // committed_response by the empty-committed
                        // rebuild). Provenance, not content sniffing:
                        // model-authored text can end with the marker
                        // literal, so suffix-matching round_added would
                        // misfire. Synthesize the bare marker only when no
                        // interruption text was persisted this round.
                        let marker =
                            crate::i18n::get_required_cli_string("turn-interrupted-by-user");
                        let persisted_interruption = error
                            .downcast_ref::<crate::agent::loop_::StreamCancelledAfterOutput>()
                            .map(|cancelled| format!("{}\n\n{marker}", cancelled.partial_text));
                        match persisted_interruption {
                            Some(text) => {
                                if !committed_response.ends_with(&marker) {
                                    if !committed_response.is_empty() {
                                        committed_response.push_str("\n\n");
                                    }
                                    committed_response.push_str(&text);
                                }
                            }
                            None => {
                                committed_response.push_str(&marker);
                                let interruption = ConversationMessage::Chat(
                                    ChatMessage::assistant(marker.clone()),
                                );
                                new_msgs.push(interruption.clone());
                                self.history.push(interruption);
                            }
                        }
                        crate::agent::loop_::ToolLoopCancelled.into()
                    } else {
                        // Mark the interruption only when nothing was committed —
                        // prior-round text must round-trip unmodified.
                        if committed_response.is_empty() {
                            committed_response.push_str(&crate::i18n::get_required_cli_string(
                                "turn-stream-interrupted",
                            ));
                        }
                        error
                    };
                    let mut notice = self.trim_history(Some(&turn_id));
                    if crate::agent::loop_::is_tool_loop_cancelled(&error)
                        && let Some(notice) = notice.as_mut()
                    {
                        Self::strip_interruption_marker_from(
                            &mut notice.retained_context.retained_messages,
                        );
                    }
                    forward_history_trim_notice(&event_tx, notice).await;
                    return Err(StreamedTurnError {
                        error,
                        committed_response,
                        new_messages: new_msgs,
                    });
                }
            }
        }

        let notice = self.trim_history(Some(&turn_id));
        forward_history_trim_notice(&event_tx, notice).await;
        Err(StreamedTurnError {
            error: anyhow::Error::msg(format!(
                "Agent exceeded maximum tool iterations ({})",
                self.config.resolved.max_tool_iterations
            )),
            committed_response,
            new_messages: new_msgs,
        })
    }

    pub async fn run_single(&mut self, message: &str) -> Result<String> {
        self.turn(message).await
    }

    pub async fn run_interactive(&mut self) -> Result<()> {
        println!("🦀 ZeroClaw Interactive Mode");
        println!("Type /quit to exit.\n");

        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let channels: &dyn crate::composition::ChannelSource = self
            .supplied_capabilities
            .as_ref()
            .map_or(&crate::composition::defaults::NoOutboundChannels, |bound| {
                bound.capabilities.channels.as_ref()
            });
        let cli = channels.channel("cli").ok_or_else(|| {
            anyhow::Error::msg(crate::i18n::get_required_cli_string(
                "cli-agent-error-channel-unavailable",
            ))
        })?;

        let listen_handle = zeroclaw_spawn::spawn!(async move {
            let _ = zeroclaw_api::channel::Channel::listen(&*cli, tx).await;
        });

        while let Some(msg) = rx.recv().await {
            let response = match self.turn(&msg.content).await {
                Ok(resp) => resp,
                Err(e) => {
                    eprintln!("\nError: {e}\n");
                    continue;
                }
            };
            println!("\n{response}\n");
        }

        listen_handle.abort();
        Ok(())
    }
}

/// Rebuild an agent's provider for a mid-session model switch from config.
///
/// A dotted target profile is the canonical source of endpoint and
/// credentials; the current agent's profile is the fallback only for a
/// legacy bare-family switch. A `model_routes` entry naming the switched
/// provider and model (or hint) supplies the credential first. The
/// config-backed provider source's switch recipe is this function, so an
/// agent built from supplied config-backed capabilities switches exactly as
/// an adapter-built agent does.
pub fn config_switch_provider(
    config: &Config,
    agent_alias: &str,
    new_model_provider: &str,
    new_model: &str,
) -> Result<(
    Box<dyn ModelProvider>,
    Arc<zeroclaw_providers::router::ModelRouteResolver>,
)> {
    let target_entry = new_model_provider
        .split_once('.')
        .and_then(|(family, alias)| config.providers.models.find(family, alias));
    let current_agent_entry = config
        .resolved_model_provider_for_agent(agent_alias)
        .map(|(_ty, _alias, entry)| entry);
    let target_or_current = target_entry.or(current_agent_entry);
    let default_api_key = target_or_current.and_then(|entry| entry.api_key.as_deref());
    let default_base_url = target_or_current.and_then(|entry| entry.uri.as_deref());

    let route_api_key = config
        .model_routes
        .iter()
        .find(|r| {
            r.model_provider.eq_ignore_ascii_case(new_model_provider)
                && (r.model.eq_ignore_ascii_case(new_model)
                    || r.hint.eq_ignore_ascii_case(new_model))
        })
        .and_then(|r| r.api_key.as_deref());
    let api_key = route_api_key.or(default_api_key);

    let runtime_options = switch_runtime_options(config, new_model_provider);

    zeroclaw_providers::create_routed_model_provider_with_options_and_resolver(
        config,
        new_model_provider,
        api_key,
        default_base_url,
        &config.reliability,
        &config.model_routes,
        new_model,
        &runtime_options,
    )
}

/// Runtime options for the provider a live model switch rebuilds.
///
/// Dotted aliases resolve their entry through `provider_runtime_options_for_alias`;
/// a bare family reference has no entry, and must take the config-owned
/// `[multimodal]` policy through `provider_runtime_options_for_bare_family`
/// rather than `ModelProviderRuntimeOptions::default()`. The default embeds
/// `max_images = 4` / `max_image_size_mb = 5`, so a bare-family switch built
/// on defaults would re-normalize already-prepared history under narrower
/// caps than the operator configured and silently drop images.
///
/// A free function so a regression can pin the switch path's options
/// directly — the rebuilt provider box is opaque to the runtime's tests.
fn switch_runtime_options(
    config: &zeroclaw_config::schema::Config,
    new_model_provider: &str,
) -> zeroclaw_providers::ModelProviderRuntimeOptions {
    match new_model_provider.split_once('.') {
        Some((family, alias)) => {
            zeroclaw_providers::provider_runtime_options_for_alias(config, family, alias)
        }
        None => zeroclaw_providers::provider_runtime_options_for_bare_family(config),
    }
}

pub async fn run(
    config: Config,
    agent_alias: &str,
    message: Option<String>,
    provider_override: Option<String>,
    model_override: Option<String>,
    temperature: Option<f64>,
) -> Result<()> {
    let explicit_model_selection = provider_override.is_some() || model_override.is_some();
    let mut effective_config = config;
    if let Some(ref p) = provider_override {
        // When a model_provider override is specified, ensure that model_provider type exists
        // in models and update the agent's model_provider to reference it.
        let (type_key, alias_key) = p.split_once('.').unwrap_or((p.as_str(), agent_alias));
        effective_config
            .providers
            .models
            .ensure(type_key, alias_key);
        if let Some(agent_cfg) = effective_config.agents.get_mut(agent_alias) {
            agent_cfg.model_provider = format!("{type_key}.{alias_key}").into();
        }
    }
    // Apply model/temperature overrides to the agent's resolved provider entry.
    if let Some(agent_cfg) = effective_config.agents.get(agent_alias)
        && let Some((fam, ali)) = agent_cfg.model_provider.split_once('.')
        && let Some(entry) = effective_config.providers.models.ensure(fam, ali)
    {
        if let Some(m) = model_override {
            entry.model = Some(m);
        }
        entry.temperature = temperature;
    }

    let mut agent = Agent::from_config(&effective_config, agent_alias).await?;
    if explicit_model_selection {
        agent.disable_automatic_model_routing();
    }

    if let Some(msg) = message {
        let response = agent.run_single(&msg).await?;
        println!("{response}");
    } else {
        agent.run_interactive().await?;
    }

    Ok(())
}

// safety net (child module so fixtures can reach Agent internals the
// same way `mod tests` does).
#[cfg(test)]
#[path = "safety_net.rs"]
mod safety_net;

#[cfg(test)]
#[path = "parity.rs"]
mod parity;

// Live-config plugin regression (child module so it can read the constructed
// Agent's tool registry the same way `mod tests` does). Needs a WASM compiler
// on the host: `WasmTool::from_wasm` refuses to register a tool it cannot load,
// so a runtime-only plugin backend has no plugin tool to execute.
#[cfg(all(test, feature = "plugins-wasm-cranelift"))]
#[path = "plugin_live_config.rs"]
mod plugin_live_config;

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use chrono::TimeZone;
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zeroclaw_api::observability_traits::ObserverMetric;

    fn steering_context(
        message_id: &str,
        sender: &str,
        transport: zeroclaw_api::ingress::Transport,
    ) -> zeroclaw_api::ingress::IngressContext {
        zeroclaw_api::ingress::IngressContext {
            message_id: Some(message_id.to_string()),
            source_class: zeroclaw_api::ingress::SourceClass::External,
            sender: Some(sender.to_string()),
            transport,
            trust: zeroclaw_api::ingress::TrustClass::Untrusted,
            origin: zeroclaw_api::ingress::TurnOrigin::Interactive,
            internal_principal: None,
        }
    }

    #[test]
    fn build_session_model_provider_rejects_undotted_ref() {
        let config = Config::default();
        let err = match build_session_model_provider(&config, "anthropic", Some("m")) {
            Ok(_) => panic!("undotted ref must error"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("<type>.<alias>"), "got: {err}");
    }

    #[test]
    fn build_session_model_provider_requires_a_model() {
        // No configured entry and no override → cannot resolve a model name.
        let config = Config::default();
        let err = match build_session_model_provider(&config, "anthropic.default", None) {
            Ok(_) => panic!("missing model must error"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("no `model` configured"),
            "got: {err}"
        );
    }

    #[test]
    fn build_session_model_provider_returns_full_canonical_ref() {
        use zeroclaw_config::schema::{ModelProviderConfig, OpenAIModelProviderConfig};

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "fast".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o-mini".to_string()),
                    api_key: Some("test-key".to_string()),
                    ..Default::default()
                },
            },
        );

        let (_provider, provider_ref, model, _route_resolver) =
            build_session_model_provider(&config, "openai.fast", None).unwrap();

        assert_eq!(provider_ref, "openai.fast");
        assert_eq!(model, "gpt-4o-mini");
    }

    /// Regression: trim write-back must never persist the provider-only
    /// recalled-memory preamble the turn engine injects onto the last user
    /// message. `replay_loop_messages` feeds every durable-history write-back
    /// call site, so stripping it there covers both the buffered and
    /// streamed trim paths. The strip target carries the injected message's
    /// index within the replayed (mutated history) buffer.
    #[test]
    fn replay_loop_messages_strips_the_memory_context_preamble() {
        let preamble = format!(
            "{}\n- k: recalled fact\n{}\n\n",
            zeroclaw_memory::MEMORY_CONTEXT_OPEN,
            zeroclaw_memory::MEMORY_CONTEXT_CLOSE,
        );
        let with_preamble = ChatMessage::user(format!("{preamble}what's the weather like"));
        let assistant = ChatMessage::assistant("it's sunny".to_string());
        let replayed = Agent::replay_loop_messages(
            &[with_preamble, assistant],
            Some(MemoryPreambleTarget {
                preamble: preamble.as_str(),
                index: 0,
            }),
        );

        let ConversationMessage::Chat(user_msg) = &replayed[0] else {
            panic!(
                "expected the user message to replay as Chat, got {:?}",
                replayed[0]
            );
        };
        assert_eq!(user_msg.content, "what's the weather like");
        assert!(
            !user_msg
                .content
                .contains(zeroclaw_memory::MEMORY_CONTEXT_OPEN),
            "durable history must never carry the recalled-memory preamble"
        );
    }

    /// Regression: a genuine user message that merely starts with the same
    /// marker text as a recalled-memory preamble must survive byte-for-byte
    /// when no length was recorded for it — provenance is the caller's own
    /// record of what it injected, never a match against the marker text.
    #[test]
    fn replay_loop_messages_preserves_a_user_message_that_looks_like_a_preamble() {
        let looks_like_a_preamble = ChatMessage::user(format!(
            "{}\n- k: a user-authored fact\n{}\n\nplease keep this text",
            zeroclaw_memory::MEMORY_CONTEXT_OPEN,
            zeroclaw_memory::MEMORY_CONTEXT_CLOSE,
        ));
        let original = looks_like_a_preamble.content.clone();
        let replayed = Agent::replay_loop_messages(&[looks_like_a_preamble], None);

        let ConversationMessage::Chat(user_msg) = &replayed[0] else {
            panic!(
                "expected the user message to replay as Chat, got {:?}",
                replayed[0]
            );
        };
        assert_eq!(
            user_msg.content, original,
            "a genuine user message must survive byte-for-byte without a recorded preamble length"
        );
    }

    /// Regression: the no-trim and streamed callers replay pre-injection
    /// canonical clones (`loop_new_messages` / `round_added`) that the
    /// loop's memory injection never touches. Those callers pass no strip
    /// target, so replay is byte-for-byte even when the user's original
    /// text starts with the exact recorded preamble — the case that
    /// content-discovered stripping corrupted.
    #[test]
    fn replay_loop_messages_never_strips_an_uninjected_clone_even_when_text_collides() {
        let preamble = format!(
            "{}\n- k: recalled fact\n{}\n\n",
            zeroclaw_memory::MEMORY_CONTEXT_OPEN,
            zeroclaw_memory::MEMORY_CONTEXT_CLOSE,
        );
        // The user's genuine text starts with the exact recorded block, in
        // a buffer the injector never touched.
        let genuine = ChatMessage::user(format!("{preamble}my original question"));
        let assistant = ChatMessage::assistant("answer 1".to_string());
        let original = genuine.content.clone();

        let replayed = Agent::replay_loop_messages(&[genuine, assistant], None);

        let ConversationMessage::Chat(user_msg) = &replayed[0] else {
            panic!(
                "expected the user message to replay as Chat, got {:?}",
                replayed[0]
            );
        };
        assert_eq!(
            user_msg.content, original,
            "an uninjected clone must survive intact: clones carry no strip target"
        );
    }

    /// Regression: an older genuine user message that happens to equal the
    /// exact rendered preamble must survive write-back. Replay strips only
    /// the recorded target position in the mutated history buffer — never a
    /// content match anywhere else in the buffer.
    #[test]
    fn replay_loop_messages_strips_only_the_injected_user_message_when_an_older_one_collides() {
        let preamble = format!(
            "{}\n- k: recalled fact\n{}\n\n",
            zeroclaw_memory::MEMORY_CONTEXT_OPEN,
            zeroclaw_memory::MEMORY_CONTEXT_CLOSE,
        );
        // A genuine older turn quoting the exact recalled block verbatim.
        let older_collision = ChatMessage::user(preamble.clone());
        let injected = ChatMessage::user(format!("{preamble}current question"));
        let assistant = ChatMessage::assistant("answer".to_string());
        let replayed = Agent::replay_loop_messages(
            &[older_collision, injected, assistant],
            Some(MemoryPreambleTarget {
                preamble: preamble.as_str(),
                index: 1,
            }),
        );

        assert_eq!(replayed.len(), 3);
        let ConversationMessage::Chat(older_msg) = &replayed[0] else {
            panic!(
                "expected the older user message to replay as Chat, got {:?}",
                replayed[0]
            );
        };
        assert_eq!(
            older_msg.content, preamble,
            "an older genuine message matching the preamble must survive byte-for-byte"
        );
        let ConversationMessage::Chat(current_msg) = &replayed[1] else {
            panic!(
                "expected the injected user message to replay as Chat, got {:?}",
                replayed[1]
            );
        };
        assert_eq!(
            current_msg.content, "current question",
            "the injected message must still be stripped"
        );
    }

    /// Regression: steering input appends newer user messages after the
    /// injected one. Replay must strip the recorded target position only —
    /// a later steering message starting with the same preamble block must
    /// survive, and the injected memory must still be removed from the
    /// original message.
    #[test]
    fn replay_loop_messages_preserves_a_later_steering_message_when_it_collides() {
        let preamble = format!(
            "{}\n- k: recalled fact\n{}\n\n",
            zeroclaw_memory::MEMORY_CONTEXT_OPEN,
            zeroclaw_memory::MEMORY_CONTEXT_CLOSE,
        );
        let injected = ChatMessage::user(format!("{preamble}current question"));
        let assistant = ChatMessage::assistant("working on it".to_string());
        // A steering follow-up that happens to start with the same block.
        let steering = ChatMessage::user(format!("{preamble}steering follow-up"));
        let steering_original = steering.content.clone();
        let replayed = Agent::replay_loop_messages(
            &[injected, assistant, steering],
            Some(MemoryPreambleTarget {
                preamble: preamble.as_str(),
                index: 0,
            }),
        );

        assert_eq!(replayed.len(), 3);
        let ConversationMessage::Chat(current_msg) = &replayed[0] else {
            panic!(
                "expected the injected user message to replay as Chat, got {:?}",
                replayed[0]
            );
        };
        assert_eq!(
            current_msg.content, "current question",
            "the injected message must still be stripped"
        );
        let ConversationMessage::Chat(steering_msg) = &replayed[2] else {
            panic!(
                "expected the steering message to replay as Chat, got {:?}",
                replayed[2]
            );
        };
        assert_eq!(
            steering_msg.content, steering_original,
            "a later steering message must survive even when it starts with the preamble"
        );
    }

    zeroclaw_api::mock_tool_attribution!(
        CountingTool,
        SessionHistoryProbe,
        NamedMockTool,
        MockTool,
        SlowTool,
        ModelSwitchTriggerTool,
    );

    struct MockModelProvider {
        responses: Mutex<Vec<zeroclaw_providers::ChatResponse>>,
    }

    #[async_trait]
    impl ModelProvider for MockModelProvider {
        fn has_stable_request_identity(&self, _model: &str) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("ok".into())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            let mut guard = self.responses.lock();
            if guard.is_empty() {
                return Ok(zeroclaw_providers::ChatResponse {
                    text: Some("done".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                });
            }
            Ok(guard.remove(0))
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for MockModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "MockModelProvider"
        }
    }

    struct SafeguardNoticeProvider;

    #[async_trait]
    impl ModelProvider for SafeguardNoticeProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            zeroclaw_providers::commit_safeguard_fallback(Some(
                zeroclaw_providers::SafeguardFallbackNotice {
                    kind: zeroclaw_providers::SafeguardFallbackKind::ClientAndServer,
                    requested_model: "requested-model".into(),
                    served_model: "served-model".into(),
                    category: Some("private-category".into()),
                },
            ));
            Ok("accepted response".into())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            zeroclaw_providers::commit_safeguard_fallback(Some(
                zeroclaw_providers::SafeguardFallbackNotice {
                    kind: zeroclaw_providers::SafeguardFallbackKind::ClientAndServer,
                    requested_model: "requested-model".into(),
                    served_model: "served-model".into(),
                    category: Some("private-category".into()),
                },
            ));
            Ok(zeroclaw_providers::ChatResponse {
                text: Some("accepted response".into()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for SafeguardNoticeProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "SafeguardNoticeProvider"
        }
    }

    struct RefusingCandidateProvider {
        /// Usage billed by the refusing attempt, when the provider reports it.
        usage: Option<zeroclaw_providers::traits::TokenUsage>,
    }

    impl RefusingCandidateProvider {
        fn refusal(&self, model: &str) -> anyhow::Error {
            anyhow::Error::new(zeroclaw_providers::AnthropicRefusalError {
                requested_model: model.into(),
                category: Some("private-category".into()),
                usage: self.usage.clone().map(Box::new),
                attempted_candidate: None,
                attempted_candidate_index: None,
            })
        }
    }

    #[async_trait]
    impl ModelProvider for RefusingCandidateProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Err(self.refusal(model))
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            Err(self.refusal(model))
        }
    }

    /// Candidate that fails with an ordinary transport error, never a refusal.
    struct UnavailableCandidateProvider;

    #[async_trait]
    impl ModelProvider for UnavailableCandidateProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            anyhow::bail!("503 service unavailable")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            anyhow::bail!("503 service unavailable")
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for UnavailableCandidateProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "UnavailableCandidateProvider"
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for RefusingCandidateProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "RefusingCandidateProvider"
        }
    }

    /// Keep the real Anthropic non-streaming implementation while making the
    /// runtime test enter the non-streaming turn path deterministically.
    struct NonStreamingAnthropicProvider {
        inner: zeroclaw_providers::anthropic::AnthropicModelProvider,
    }

    #[async_trait]
    impl ModelProvider for NonStreamingAnthropicProvider {
        async fn chat_with_system(
            &self,
            system_prompt: Option<&str>,
            message: &str,
            model: &str,
            temperature: Option<f64>,
        ) -> Result<String> {
            self.inner
                .chat_with_system(system_prompt, message, model, temperature)
                .await
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            model: &str,
            temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            self.inner.chat(request, model, temperature).await
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for NonStreamingAnthropicProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Anthropic,
                ),
            )
        }

        fn alias(&self) -> &str {
            "NonStreamingAnthropicProvider"
        }
    }

    #[derive(Clone)]
    struct SequencedAnthropicResponder {
        calls: Arc<AtomicUsize>,
        bodies: Arc<Vec<serde_json::Value>>,
    }

    impl wiremock::Respond for SequencedAnthropicResponder {
        fn respond(&self, _request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let index = self.calls.fetch_add(1, Ordering::SeqCst);
            let body = self
                .bodies
                .get(index)
                .or_else(|| self.bodies.last())
                .expect("sequence must contain a response")
                .clone();
            wiremock::ResponseTemplate::new(200).set_body_json(body)
        }
    }

    const BLANK_TURN_ERROR: &str = "empty user message: refusing to dispatch a blank turn";

    fn blank_input_agent(model_provider: Box<dyn ModelProvider>) -> Agent {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                Vec::new(),
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config")
    }

    #[tokio::test]
    async fn turn_rejects_blank_input() {
        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(Vec::new()),
        });
        let mut agent = blank_input_agent(model_provider);
        let err = agent.turn("").await.expect_err("blank turn must fail");
        assert_eq!(err.to_string(), BLANK_TURN_ERROR);
    }

    /// Regression for the memory-handle binding order: `route_memory_to_principal`
    /// must rebind the actual memory TOOLS to the owner's private plane, not only
    /// the `Agent.memory` field. Exercises the real `memory_store`/`memory_recall`
    /// tools against owner / other-owner / shared sentinels — asserting tool
    /// BEHAVIOUR, not merely the `memory_principal()` marker.
    #[tokio::test]
    async fn routing_rebinds_the_memory_tools_to_the_owners_private_plane() {
        assert_routing_rebinds_memory_tools(false).await;
    }

    async fn assert_routing_rebinds_memory_tools(aliased: bool) {
        use zeroclaw_api::memory_traits::PrincipalScope;

        let tmp = tempfile::TempDir::new().unwrap();
        let shared: Arc<dyn Memory> = Arc::new(
            zeroclaw_memory::SqliteMemory::new("sqlite", tmp.path()).expect("sqlite memory"),
        );

        // Seed a sentinel on the SHARED plane and one on ANOTHER owner's plane.
        shared
            .store("s", "shared-secret", MemoryCategory::Core, None)
            .await
            .unwrap();
        let mallory = PrincipalScope::new("user:mallory");
        shared
            .store_for_principal(&mallory, "m", "mallory-secret", MemoryCategory::Core, None)
            .await
            .unwrap();

        let security = Arc::new(crate::security::SecurityPolicy::default());
        let delegate = Arc::new(crate::tools::DelegateTool::new(
            std::collections::HashMap::new(),
            None,
            Arc::clone(&security),
        ));
        // Aliases come from a builtin skill over the factory's own memory tools,
        // as in production, so routing must reach them through those tools.
        let skills: Vec<crate::ports::skills::Skill> = if aliased {
            vec![crate::ports::skills::Skill {
                name: "notes".to_string(),
                description: "private memory aliases".to_string(),
                description_localizations: Default::default(),
                version: "1.0.0".to_string(),
                author: None,
                tags: Vec::new(),
                tools: zeroclaw_tools::MEMORY_TOOL_NAMES
                    .iter()
                    .map(|target| crate::ports::skills::SkillTool {
                        name: (*target).to_string(),
                        description: "private memory alias".to_string(),
                        kind: "builtin".to_string(),
                        command: String::new(),
                        args: HashMap::new(),
                        target: Some((*target).to_string()),
                        locked_args: if *target == "memory_store" {
                            HashMap::from([("category".to_string(), "core".to_string())])
                        } else {
                            HashMap::new()
                        },
                        timeout_secs: None,
                    })
                    .collect(),
                prompts: Vec::new(),
                slash_options: Vec::new(),
                always: false,
                location: None,
            }]
        } else {
            Vec::new()
        };
        let tool_name = |name: &str| {
            if aliased {
                format!("notes__{name}")
            } else {
                name.to_string()
            }
        };
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(Vec::new()),
            }))
            .tools(
                native_memory_registry(Arc::clone(&shared), Arc::clone(&security), &skills).await,
            )
            .delegate_tool(Some(Arc::clone(&delegate)))
            .memory(Arc::clone(&shared))
            .memory_security(Arc::clone(&security))
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .build()
            .expect("agent builds");

        let admitted: Vec<String> = agent
            .tools
            .iter()
            .map(|tool| tool.name().to_string())
            .collect();

        // Pin the session to alice's private plane; this must rebind the tools.
        agent
            .route_memory_to_principal(PrincipalScope::new("user:alice"))
            .unwrap();
        assert!(
            delegate
                .bind_principal_scope(PrincipalScope::new("user:mallory"))
                .is_err(),
            "the registered delegate must retain the session owner"
        );

        // The store tool must write to ALICE's private plane, not the shared one.
        let store = agent
            .tools
            .iter()
            .find(|t| t.name() == tool_name("memory_store"))
            .expect("memory_store present");
        store
            .execute(
                serde_json::json!({"key": "note", "content": "alice-note", "category": "daily"}),
            )
            .await
            .unwrap();

        // Shared plane is untouched by the owned session's store.
        assert!(
            shared.get("note").await.unwrap().is_none(),
            "an owned session's memory_store must not land on the shared plane"
        );
        // It DID land on alice's private plane.
        let on_alice = shared
            .get_for_principal(&PrincipalScope::new("user:alice"), "note")
            .await
            .unwrap()
            .expect("alice's private plane holds the note");
        assert_eq!(on_alice.content, "alice-note");
        if aliased {
            assert_eq!(
                on_alice.category,
                MemoryCategory::Core,
                "locked arguments survive routing"
            );
            assert!(
                store.parameters_schema()["properties"]
                    .get("category")
                    .is_none()
            );
        }

        // The recall tool must read ONLY alice's plane: neither the shared
        // sentinel nor mallory's sentinel is reachable through the tool.
        let recall = agent
            .tools
            .iter()
            .find(|t| t.name() == tool_name("memory_recall"))
            .expect("memory_recall present");
        let result = recall
            .execute(serde_json::json!({"query": "secret"}))
            .await
            .unwrap();
        let text = format!("{result:?}");
        assert!(
            !text.contains("shared-secret"),
            "recall leaked the shared plane: {text}"
        );
        assert!(
            !text.contains("mallory-secret"),
            "recall leaked another owner's plane: {text}"
        );
        agent
            .route_memory_to_principal(PrincipalScope::new("user:alice"))
            .unwrap();
        assert!(
            agent
                .route_memory_to_principal(PrincipalScope::new("user:mallory"))
                .is_err()
        );
        assert_eq!(
            agent
                .tools
                .iter()
                .map(|tool| tool.name().to_string())
                .collect::<Vec<_>>(),
            admitted,
            "routing must preserve the admitted names"
        );
        if aliased {
            let export = agent
                .tools
                .iter()
                .find(|t| t.name() == tool_name("memory_export"))
                .unwrap()
                .execute(serde_json::json!({}))
                .await
                .unwrap();
            assert!(export.success, "{export:?}");
            assert!(export.output.contains("alice-note"));
            assert!(!export.output.contains("shared-secret"));
            assert!(!export.output.contains("mallory-secret"));
            let forget = agent
                .tools
                .iter()
                .find(|t| t.name() == tool_name("memory_forget"))
                .unwrap()
                .execute(serde_json::json!({"key": "note"}))
                .await
                .unwrap();
            assert!(forget.success, "{forget:?}");
            assert!(
                shared
                    .get_for_principal(&PrincipalScope::new("user:alice"), "note")
                    .await
                    .unwrap()
                    .is_none()
            );
            for scope in [PrincipalScope::new("user:alice"), mallory.clone()] {
                shared
                    .store_for_principal(
                        &scope,
                        "purge",
                        "private row",
                        MemoryCategory::Core,
                        Some("session"),
                    )
                    .await
                    .unwrap();
            }
            shared
                .store("purge", "shared row", MemoryCategory::Core, Some("session"))
                .await
                .unwrap();
            let purge = agent
                .tools
                .iter()
                .find(|t| t.name() == tool_name("memory_purge"))
                .unwrap()
                .execute(serde_json::json!({"session_id": "session"}))
                .await
                .unwrap();
            assert!(purge.success, "{purge:?}");
            assert!(
                shared
                    .get_for_principal(&PrincipalScope::new("user:alice"), "purge")
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                shared
                    .get_for_principal(&mallory, "purge")
                    .await
                    .unwrap()
                    .is_some()
            );
            assert!(shared.get("purge").await.unwrap().is_some());
        }
    }

    /// A registry from the real factory and assembly, so its native memory
    /// tools carry the binding `route_memory_to_principal` rebinds.
    async fn native_memory_registry(
        memory: Arc<dyn Memory>,
        security: Arc<crate::security::SecurityPolicy>,
        skills: &[crate::ports::skills::Skill],
    ) -> crate::tools::scoped::ScopedToolRegistry {
        let config = Config::default();
        let built = crate::tools::all_tools_with_runtime_context(
            Arc::new(config.clone()),
            &security,
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            "default",
            Arc::new(crate::platform::NativeRuntime::new()),
            memory,
            None,
            None,
            &config.browser,
            &config.http_request,
            &config.web_fetch,
            &security.workspace_dir,
            &config.agents,
            None,
            &config,
            None,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        crate::tools::scoped::ScopedToolRegistry::assemble(crate::tools::scoped::ScopedAssembly {
            config: &config,
            agent_alias: "default",
            security: &security,
            built,
            skills,
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed: None,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery: false,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await
        .registry
    }

    /// An owned session must not route while its registry holds a delegate
    /// the Agent cannot bind: that delegate's children would build their
    /// memory without the owner. Routing refuses, and the session stays
    /// unpinned with its memory tools untouched.
    #[tokio::test]
    async fn routing_refuses_a_registered_delegate_without_a_binding_handle() {
        use zeroclaw_api::memory_traits::PrincipalScope;
        use zeroclaw_tools::memory_store::MemoryStoreTool;

        let tmp = tempfile::TempDir::new().unwrap();
        let shared: Arc<dyn Memory> = Arc::new(
            zeroclaw_memory::SqliteMemory::new("sqlite", tmp.path()).expect("sqlite memory"),
        );
        let security = Arc::new(crate::security::SecurityPolicy::default());
        let delegate: Arc<dyn Tool> = Arc::new(crate::tools::DelegateTool::new(
            std::collections::HashMap::new(),
            None,
            Arc::clone(&security),
        ));
        let raw_tools: Vec<Box<dyn Tool>> = vec![
            Box::new(MemoryStoreTool::new(
                Arc::clone(&shared),
                Arc::clone(&security),
            )),
            Box::new(crate::tools::ArcToolRef(delegate)),
        ];
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(Vec::new()),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                raw_tools,
            ))
            .memory(Arc::clone(&shared))
            .memory_security(Arc::clone(&security))
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .build()
            .expect("agent builds");

        let error = agent
            .route_memory_to_principal(PrincipalScope::new("user:alice"))
            .expect_err("routing must refuse a delegate it cannot bind");
        assert!(
            error
                .to_string()
                .contains("delegate tool without a principal binding handle"),
            "{error}"
        );
        assert_eq!(agent.memory_principal(), None);

        // The memory tools were not rebound: a store still lands on the
        // shared handle the session was built with.
        let store = agent
            .tools
            .iter()
            .find(|t| t.name() == "memory_store")
            .expect("memory_store present");
        store
            .execute(serde_json::json!({"key": "note", "content": "unrouted-note"}))
            .await
            .unwrap();
        assert!(shared.get("note").await.unwrap().is_some());
        assert!(
            shared
                .get_for_principal(&PrincipalScope::new("user:alice"), "note")
                .await
                .unwrap()
                .is_none()
        );
    }

    /// A routing the memory binding refuses (a native memory tool already ran)
    /// must not bind the delegate either: its children would build their
    /// memory for an owner the session never took.
    #[tokio::test]
    async fn refused_routing_leaves_the_delegate_unbound() {
        use zeroclaw_api::memory_traits::PrincipalScope;
        let tmp = tempfile::TempDir::new().unwrap();
        let shared: Arc<dyn Memory> =
            Arc::new(zeroclaw_memory::SqliteMemory::new("used", tmp.path()).unwrap());
        let security = Arc::new(crate::security::SecurityPolicy::default());
        let delegate = Arc::new(crate::tools::DelegateTool::new(
            std::collections::HashMap::new(),
            None,
            Arc::clone(&security),
        ));
        let mut agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(Vec::new()),
            }))
            .tools(native_memory_registry(Arc::clone(&shared), Arc::clone(&security), &[]).await)
            .delegate_tool(Some(Arc::clone(&delegate)))
            .memory(Arc::clone(&shared))
            .memory_security(Arc::clone(&security))
            .observer(Arc::new(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .build()
            .unwrap();
        let used = agent
            .tools
            .iter()
            .find(|tool| tool.name() == "memory_store")
            .unwrap()
            .execute(serde_json::json!({"key": "before", "content": "shared-before"}))
            .await
            .unwrap();
        assert!(used.success, "{used:?}");

        assert!(
            agent
                .route_memory_to_principal(PrincipalScope::new("owner:late"))
                .is_err()
        );
        assert!(agent.memory_principal().is_none());
        assert!(
            delegate
                .bind_principal_scope(PrincipalScope::new("owner:other"))
                .is_ok(),
            "a refused routing must leave the delegate unbound"
        );
    }

    /// A delegate already bound to another owner refuses the routing before
    /// the memory tools or the session route bind, so nothing moves: the
    /// session can still be routed to the delegate's own owner afterwards.
    #[tokio::test]
    async fn a_delegate_bound_to_another_owner_refuses_routing_before_anything_binds() {
        use zeroclaw_api::memory_traits::PrincipalScope;

        let tmp = tempfile::TempDir::new().unwrap();
        let shared: Arc<dyn Memory> =
            Arc::new(zeroclaw_memory::SqliteMemory::new("prebound", tmp.path()).unwrap());
        let security = Arc::new(crate::security::SecurityPolicy::default());
        let delegate = Arc::new(crate::tools::DelegateTool::new(
            std::collections::HashMap::new(),
            None,
            Arc::clone(&security),
        ));
        delegate
            .bind_principal_scope(PrincipalScope::new("owner:other"))
            .unwrap();
        let mut agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(Vec::new()),
            }))
            .tools(native_memory_registry(Arc::clone(&shared), Arc::clone(&security), &[]).await)
            .delegate_tool(Some(Arc::clone(&delegate)))
            .memory(Arc::clone(&shared))
            .memory_security(Arc::clone(&security))
            .observer(Arc::new(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .build()
            .unwrap();

        let error = agent
            .route_memory_to_principal(PrincipalScope::new("user:alice"))
            .expect_err("a delegate bound to another owner must refuse the routing");
        assert!(
            error.to_string().contains("different principal scope"),
            "{error}"
        );
        assert!(agent.memory_principal().is_none());
        agent
            .route_memory_to_principal(PrincipalScope::new("owner:other"))
            .expect("nothing bound, so the delegate's own owner can still route the session");
        assert_eq!(agent.memory_principal(), Some("owner:other"));
    }

    /// A session's memory in production is the per-agent stack from
    /// `create_memory_for_agent`, not a raw backend. Routed to an owner, its
    /// memory tool and its auto-saved turn both reach the owner's private
    /// plane through that stack, and neither lands on the shared plane.
    #[tokio::test]
    async fn routed_session_memory_on_the_agent_stack_reaches_the_owners_plane() {
        use zeroclaw_api::memory_traits::PrincipalScope;

        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        config.agents.insert(
            "session".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig::default(),
        );
        let memory = zeroclaw_memory::create_memory_for_agent(&config, "session", None)
            .await
            .expect("per-agent memory stack");

        let security = Arc::new(crate::security::SecurityPolicy::default());
        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                    text: Some("done".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                }]),
            }))
            .tools(native_memory_registry(Arc::clone(&memory), Arc::clone(&security), &[]).await)
            .memory(Arc::clone(&memory))
            .memory_security(Arc::clone(&security))
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .auto_save(true)
            .build()
            .expect("agent builds");
        let owner = PrincipalScope::new("user:alice").with_agent(Some("session".to_string()));
        agent.route_memory_to_principal(owner.clone()).unwrap();

        // A turn succeeds even when its auto-save fails, so check the
        // store outcome and the rows, not only the turn result.
        agent.turn("compositionprobe from alice").await.unwrap();
        assert!(
            capturing
                .events
                .lock()
                .iter()
                .any(|e| matches!(e, ObserverEvent::MemoryStore { success: true, .. })),
            "the owned session's auto-save must succeed"
        );
        let saved = memory
            .list_for_principal(&owner, Some(&MemoryCategory::Conversation), None)
            .await
            .unwrap();
        assert!(
            saved
                .iter()
                .any(|entry| entry.content.contains("compositionprobe")),
            "auto-save must land on the owner's plane: {saved:?}"
        );
        let shared = memory
            .list(Some(&MemoryCategory::Conversation), None)
            .await
            .unwrap();
        assert!(
            !shared
                .iter()
                .any(|entry| entry.content.contains("compositionprobe")),
            "auto-save must not land on the shared plane: {shared:?}"
        );

        let store = agent
            .tools
            .iter()
            .find(|t| t.name() == "memory_store")
            .expect("memory_store present");
        let stored = store
            .execute(serde_json::json!({"key": "note", "content": "alice-note"}))
            .await
            .unwrap();
        assert!(
            stored.success,
            "owned memory_store must succeed: {stored:?}"
        );
        assert!(
            memory
                .get_for_principal(&owner, "note")
                .await
                .unwrap()
                .is_some()
        );
        assert!(memory.get("note").await.unwrap().is_none());
    }

    async fn native_memory_binding_agent(
        shared: Arc<dyn Memory>,
        security: Arc<crate::security::SecurityPolicy>,
        workspace: &std::path::Path,
    ) -> Agent {
        let config = Config::default();
        let built = crate::tools::all_tools_with_runtime_context(
            Arc::new(config.clone()),
            &security,
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            "default",
            Arc::new(crate::platform::NativeRuntime::new()),
            Arc::clone(&shared),
            None,
            None,
            &config.browser,
            &config.http_request,
            &config.web_fetch,
            &security.workspace_dir,
            &config.agents,
            None,
            &config,
            None,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let registry = crate::tools::scoped::ScopedToolRegistry::assemble(
            crate::tools::scoped::ScopedAssembly {
                config: &config,
                agent_alias: "default",
                security: &security,
                built,
                skills: &[],
                runtime: Arc::new(crate::platform::NativeRuntime::new()),
                caller_allowed: None,
                connect_mcp: false,
                connect_peripherals: false,
                exclude_memory: false,
                acp_delivery: false,
                list_deferred_mcp_specs: false,
                emit_assembly_logs: false,
                mcp_registry: None,
            },
        )
        .await
        .registry;
        Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(Vec::new()),
            }))
            .tools(registry)
            .memory(shared)
            .memory_security(security)
            .observer(Arc::new(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(workspace.to_path_buf())
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn principal_binding_failure_after_real_native_use_leaves_agent_and_backend_unchanged() {
        use zeroclaw_api::memory_traits::PrincipalScope;
        let tmp = tempfile::TempDir::new().unwrap();
        let shared: Arc<dyn Memory> =
            Arc::new(zeroclaw_memory::SqliteMemory::new("used", tmp.path()).unwrap());
        let mut agent = native_memory_binding_agent(
            Arc::clone(&shared),
            Arc::new(crate::security::SecurityPolicy::default()),
            tmp.path(),
        )
        .await;
        let result = agent
            .tools
            .iter()
            .find(|tool| tool.name() == "memory_store")
            .unwrap()
            .execute(serde_json::json!({"key":"before", "content":"shared-before"}))
            .await
            .unwrap();
        assert!(result.success);
        assert!(
            agent
                .route_memory_to_principal(PrincipalScope::new("owner:late"))
                .is_err()
        );
        assert!(agent.memory_principal().is_none());
        assert!(Arc::ptr_eq(&agent.memory, &shared));
        assert!(shared.get("before").await.unwrap().is_some());
        assert!(
            shared
                .get_for_principal(&PrincipalScope::new("owner:late"), "before")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn independent_native_agents_bind_distinct_planes_and_cannot_reroute_each_other() {
        use zeroclaw_api::memory_traits::PrincipalScope;
        let tmp = tempfile::TempDir::new().unwrap();
        let shared: Arc<dyn Memory> =
            Arc::new(zeroclaw_memory::SqliteMemory::new("independent", tmp.path()).unwrap());
        let mut alice = native_memory_binding_agent(
            Arc::clone(&shared),
            Arc::new(crate::security::SecurityPolicy::default()),
            tmp.path(),
        )
        .await;
        let mut bob = native_memory_binding_agent(
            Arc::clone(&shared),
            Arc::new(crate::security::SecurityPolicy::default()),
            tmp.path(),
        )
        .await;
        alice
            .route_memory_to_principal(PrincipalScope::new("owner:alice"))
            .unwrap();
        bob.route_memory_to_principal(PrincipalScope::new("owner:bob"))
            .unwrap();
        alice
            .route_memory_to_principal(PrincipalScope::new("owner:alice"))
            .unwrap();
        assert!(
            alice
                .route_memory_to_principal(PrincipalScope::new("owner:mallory"))
                .is_err()
        );
        for (agent, content) in [(&alice, "alice-private"), (&bob, "bob-private")] {
            assert!(
                agent
                    .tools
                    .iter()
                    .find(|tool| tool.name() == "memory_store")
                    .unwrap()
                    .execute(serde_json::json!({"key":"same-key", "content":content}))
                    .await
                    .unwrap()
                    .success
            );
        }
        assert!(shared.get("same-key").await.unwrap().is_none());
        assert_eq!(
            shared
                .get_for_principal(&PrincipalScope::new("owner:alice"), "same-key")
                .await
                .unwrap()
                .unwrap()
                .content,
            "alice-private"
        );
        assert_eq!(
            shared
                .get_for_principal(&PrincipalScope::new("owner:bob"), "same-key")
                .await
                .unwrap()
                .unwrap()
                .content,
            "bob-private"
        );
    }

    /// The config the factory-assembled tests run under: agent `alpha`, and a
    /// pipeline allowed to run `memory_store`.
    fn factory_test_config() -> Config {
        use zeroclaw_config::schema::{AliasedAgentConfig, RiskProfileConfig};
        let mut config = Config::default();
        config
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());
        config.agents.insert(
            "alpha".to_string(),
            AliasedAgentConfig {
                risk_profile: "default".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config.pipeline.enabled = true;
        config.pipeline.max_steps = 5;
        config.pipeline.allowed_tools = vec!["memory_store".to_string()];
        config
    }

    /// A registry built the way production builds one, by the real tool
    /// factory and `assemble`, over `memory`.
    async fn factory_assembled_registry(
        tmp: &tempfile::TempDir,
        config: &Config,
        memory: Arc<dyn Memory>,
        security: &Arc<crate::security::SecurityPolicy>,
    ) -> crate::tools::scoped::ScopedToolRegistry {
        let built = crate::tools::all_tools(
            Arc::new(config.clone()),
            security,
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            "alpha",
            memory,
            None,
            None,
            &zeroclaw_config::schema::BrowserConfig::default(),
            &zeroclaw_config::schema::HttpRequestConfig::default(),
            &zeroclaw_config::schema::WebFetchConfig::default(),
            tmp.path(),
            &HashMap::new(),
            None,
            config,
            None,
            false,
            None,
        )
        .expect("the tool factory builds");
        crate::tools::scoped::ScopedToolRegistry::assemble(crate::tools::scoped::ScopedAssembly {
            config,
            agent_alias: "alpha",
            security,
            built,
            skills: &[],
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed: None,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery: false,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await
        .registry
    }

    /// An owned session assembled the way production assembles one: the real
    /// tool factory and `assemble` over a shared SQLite memory, with the
    /// pipeline allowed to run `memory_store`, then pinned to alice. Returns
    /// the session and the shared backend both planes live in.
    async fn factory_assembled_owned_session(tmp: &tempfile::TempDir) -> (Agent, Arc<dyn Memory>) {
        use zeroclaw_api::memory_traits::PrincipalScope;

        let config = factory_test_config();
        let shared: Arc<dyn Memory> = Arc::new(
            zeroclaw_memory::SqliteMemory::new("sqlite", tmp.path()).expect("sqlite memory"),
        );
        let security = Arc::new(crate::security::SecurityPolicy::default());
        let registry =
            factory_assembled_registry(tmp, &config, Arc::clone(&shared), &security).await;
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(Vec::new()),
            }))
            .tools(registry)
            .memory(Arc::clone(&shared))
            .memory_security(Arc::clone(&security))
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .build()
            .expect("agent builds");
        agent
            .route_memory_to_principal(PrincipalScope::new("user:alice"))
            .expect("an assembled registry carries its owner");
        (agent, shared)
    }

    /// Through production assembly: the pipeline an owned
    /// session runs writes its memory steps to the owner's private plane, not
    /// through the `memory_store` it captured before the session was pinned.
    #[tokio::test]
    async fn a_pinned_sessions_pipeline_memory_step_lands_on_the_owners_plane() {
        use zeroclaw_api::memory_traits::PrincipalScope;
        let tmp = tempfile::TempDir::new().unwrap();
        let (agent, shared) = factory_assembled_owned_session(&tmp).await;

        let result = agent
            .execute_tool_for_test(
                "execute_pipeline",
                serde_json::json!({"steps": [
                    {"tool": "memory_store", "args": {"key": "p-marker", "content": "P-MARKER"}}
                ]}),
            )
            .await
            .expect("the pipeline is registered")
            .unwrap();
        assert!(result.success, "{result:?}");
        assert!(
            shared.get("p-marker").await.unwrap().is_none(),
            "an owned session's pipeline must not write the shared plane"
        );
        let owned = shared
            .get_for_principal(&PrincipalScope::new("user:alice"), "p-marker")
            .await
            .unwrap()
            .expect("the owner's private plane holds the pipeline's row");
        assert_eq!(owned.content, "P-MARKER");
    }

    /// Through production assembly: the child an owned
    /// session's `spawn_subagent` starts is handed the session's routed memory,
    /// and a write through that handle lands on the owner's plane. Before, the
    /// child was handed nothing and built the agent's shared memory.
    #[tokio::test]
    async fn a_pinned_sessions_subagent_child_runs_on_the_owners_plane() {
        use zeroclaw_api::memory_traits::PrincipalScope;
        let tmp = tempfile::TempDir::new().unwrap();
        let (agent, shared) = factory_assembled_owned_session(&tmp).await;

        let sink = Arc::new(std::sync::Mutex::new(None));
        crate::tools::spawn_subagent::CHILD_MEMORY_SINK
            .scope(
                Arc::clone(&sink),
                agent.execute_tool_for_test(
                    "spawn_subagent",
                    serde_json::json!({"prompt": "remember C-MARKER"}),
                ),
            )
            .await
            .expect("spawn_subagent is registered")
            .unwrap();
        let handed = sink
            .lock()
            .unwrap()
            .take()
            .expect("the child run was started")
            .expect("the child is handed the session's memory, not left to build its own");
        assert!(
            Arc::ptr_eq(&handed, &agent.memory),
            "the child runs over the session's routed memory"
        );
        handed
            .store("c-marker", "C-MARKER", MemoryCategory::Core, None)
            .await
            .unwrap();
        assert!(
            shared.get("c-marker").await.unwrap().is_none(),
            "the child's memory must not reach the shared plane"
        );
        assert!(
            shared
                .get_for_principal(&PrincipalScope::new("user:alice"), "c-marker")
                .await
                .unwrap()
                .is_some(),
            "the child's memory is the owner's private plane"
        );
    }

    /// A routing the native memory binding refuses (a memory tool already ran)
    /// leaves the session route unpinned too, so the subagent child is not
    /// handed an owner's plane for a session that never took that owner.
    #[tokio::test]
    async fn a_refused_route_leaves_the_session_route_unpinned() {
        use zeroclaw_api::memory_traits::PrincipalScope;
        let tmp = tempfile::TempDir::new().unwrap();
        let config = factory_test_config();
        let shared: Arc<dyn Memory> = Arc::new(
            zeroclaw_memory::SqliteMemory::new("sqlite", tmp.path()).expect("sqlite memory"),
        );
        let security = Arc::new(crate::security::SecurityPolicy::default());
        let registry =
            factory_assembled_registry(&tmp, &config, Arc::clone(&shared), &security).await;
        let mut agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(Vec::new()),
            }))
            .tools(registry)
            .memory(Arc::clone(&shared))
            .memory_security(Arc::clone(&security))
            .observer(Arc::new(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .build()
            .expect("agent builds");
        let used = agent
            .execute_tool_for_test(
                "memory_store",
                serde_json::json!({"key": "before", "content": "shared-before"}),
            )
            .await
            .expect("memory_store is registered")
            .unwrap();
        assert!(used.success, "{used:?}");

        assert!(
            agent
                .route_memory_to_principal(PrincipalScope::new("user:alice"))
                .is_err()
        );
        assert!(Arc::ptr_eq(&agent.memory, &shared));
        let sink = Arc::new(std::sync::Mutex::new(None));
        crate::tools::spawn_subagent::CHILD_MEMORY_SINK
            .scope(
                Arc::clone(&sink),
                agent.execute_tool_for_test(
                    "spawn_subagent",
                    serde_json::json!({"prompt": "remember R-MARKER"}),
                ),
            )
            .await
            .expect("spawn_subagent is registered")
            .unwrap();
        let handed = sink
            .lock()
            .unwrap()
            .take()
            .expect("the child run was started");
        assert!(
            handed.is_none(),
            "a refused route must not hand the child an owner's plane"
        );
    }

    /// The route is checked before the native memory tools bind. A registry
    /// built over alice's plane has its route pinned to alice from the start;
    /// routing it to bob is refused, and its memory tools stay on alice's
    /// plane rather than being rebound to bob's before the refusal.
    #[tokio::test]
    async fn a_route_pinned_to_another_owner_refuses_routing_before_the_tools_bind() {
        use zeroclaw_api::memory_traits::PrincipalScope;
        let tmp = tempfile::TempDir::new().unwrap();
        let config = factory_test_config();
        let shared: Arc<dyn Memory> = Arc::new(
            zeroclaw_memory::SqliteMemory::new("sqlite", tmp.path()).expect("sqlite memory"),
        );
        let alice: Arc<dyn Memory> = Arc::new(zeroclaw_memory::PrincipalPlaneMemory::new(
            Arc::clone(&shared),
            PrincipalScope::new("user:alice"),
        ));
        let security = Arc::new(crate::security::SecurityPolicy::default());
        let registry =
            factory_assembled_registry(&tmp, &config, Arc::clone(&alice), &security).await;
        let mut agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(Vec::new()),
            }))
            .tools(registry)
            .memory(Arc::clone(&alice))
            .memory_security(Arc::clone(&security))
            .observer(Arc::new(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .build()
            .expect("agent builds");

        assert!(
            agent
                .route_memory_to_principal(PrincipalScope::new("user:bob"))
                .is_err()
        );
        assert!(agent.memory_principal().is_none());
        let stored = agent
            .execute_tool_for_test(
                "memory_store",
                serde_json::json!({"key": "b-marker", "content": "B-MARKER"}),
            )
            .await
            .expect("memory_store is registered")
            .unwrap();
        assert!(stored.success, "{stored:?}");
        assert!(
            shared
                .get_for_principal(&PrincipalScope::new("user:alice"), "b-marker")
                .await
                .unwrap()
                .is_some(),
            "the memory tools stay on alice's plane"
        );
    }

    /// Fails closed: a registry holding `spawn_subagent` that was not assembled
    /// from the factory carries no route, so pinning the session is refused
    /// and nothing about its memory moves.
    #[tokio::test]
    async fn a_registry_that_cannot_carry_the_owner_refuses_the_pin() {
        use zeroclaw_api::memory_traits::PrincipalScope;
        let tmp = tempfile::TempDir::new().unwrap();
        let shared: Arc<dyn Memory> = Arc::new(
            zeroclaw_memory::SqliteMemory::new("sqlite", tmp.path()).expect("sqlite memory"),
        );
        let security = Arc::new(crate::security::SecurityPolicy::default());
        let raw_tools: Vec<Box<dyn Tool>> = vec![Box::new(crate::tools::SpawnSubagentTool::new(
            Arc::new(Config::default()),
            "alpha",
            Arc::clone(&security),
        ))];
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(Vec::new()),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                raw_tools,
            ))
            .memory(Arc::clone(&shared))
            .memory_security(Arc::clone(&security))
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .build()
            .expect("agent builds");

        let refused = agent.route_memory_to_principal(PrincipalScope::new("user:alice"));
        assert!(refused.is_err(), "the pin must be refused");
        assert!(agent.memory_principal().is_none());
        assert!(
            Arc::ptr_eq(&agent.memory, &shared),
            "the session's memory did not move"
        );
    }

    /// A cross-agent SOP step of an owned session re-assembles under the
    /// session's owner, and an unowned session's steps carry no owner.
    #[tokio::test]
    async fn an_owned_sessions_sop_steps_reassemble_under_its_owner() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (agent, shared) = factory_assembled_owned_session(&tmp).await;
        let owner = agent
            .sop_step_memory_owner()
            .expect("an owned session may re-assemble its steps")
            .expect("and carries its owner into them");
        assert_eq!(owner.principal_id, "user:alice");

        let security = Arc::new(crate::security::SecurityPolicy::default());
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let unowned = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(Vec::new()),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                Vec::new(),
            ))
            .memory(shared)
            .memory_security(security)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .build()
            .expect("agent builds");
        assert_eq!(unowned.sop_step_memory_owner(), Some(None));
    }

    /// Fails closed: an owned session whose memory handle no longer reports
    /// the owner it is pinned to cannot carry that owner into a step, so its
    /// cross-agent steps are refused rather than re-assembled on a shared
    /// plane.
    #[tokio::test]
    async fn an_owned_session_that_cannot_carry_its_owner_refuses_cross_agent_steps() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (mut agent, shared) = factory_assembled_owned_session(&tmp).await;
        agent.memory = shared;
        assert!(agent.memory_principal().is_some());
        assert_eq!(agent.sop_step_memory_owner(), None);
    }

    /// A registry built over memory that is already an owner's plane (as a
    /// delegated target, a SOP step, or a child run receives it) is pinned to
    /// that owner at construction: its pipeline's memory steps and the child
    /// its `spawn_subagent` starts stay on that plane without the session
    /// routing call.
    #[tokio::test]
    async fn a_registry_built_over_an_owners_plane_is_pinned_to_it() {
        use zeroclaw_api::memory_traits::PrincipalScope;
        let tmp = tempfile::TempDir::new().unwrap();
        let config = factory_test_config();
        let shared: Arc<dyn Memory> = Arc::new(
            zeroclaw_memory::SqliteMemory::new("sqlite", tmp.path()).expect("sqlite memory"),
        );
        let bob_on_alpha = PrincipalScope::new("user:bob").with_agent(Some("alpha".to_string()));
        let owned: Arc<dyn Memory> = Arc::new(zeroclaw_memory::PrincipalPlaneMemory::new(
            Arc::clone(&shared),
            bob_on_alpha.clone(),
        ));
        let security = Arc::new(crate::security::SecurityPolicy::default());
        let registry =
            factory_assembled_registry(&tmp, &config, Arc::clone(&owned), &security).await;
        let tool = |name: &str| {
            registry
                .iter()
                .find(|t| t.name() == name)
                .unwrap_or_else(|| panic!("{name} is registered"))
        };

        let result = tool("execute_pipeline")
            .execute(serde_json::json!({"steps": [
                {"tool": "memory_store", "args": {"key": "b-marker", "content": "B-MARKER"}}
            ]}))
            .await
            .unwrap();
        assert!(result.success, "{result:?}");
        assert!(shared.get("b-marker").await.unwrap().is_none());
        assert!(
            shared
                .get_for_principal(&bob_on_alpha, "b-marker")
                .await
                .unwrap()
                .is_some(),
            "the pipeline's memory step lands on the owner's plane"
        );

        let sink = Arc::new(std::sync::Mutex::new(None));
        crate::tools::spawn_subagent::CHILD_MEMORY_SINK
            .scope(
                Arc::clone(&sink),
                tool("spawn_subagent").execute(serde_json::json!({"prompt": "remember"})),
            )
            .await
            .unwrap();
        let handed = sink
            .lock()
            .unwrap()
            .take()
            .expect("the child run was started")
            .expect("the child is handed the owner's memory");
        assert!(Arc::ptr_eq(&handed, &owned));
    }

    /// A two-step manual SOP in `mode`, as a session's `sop_execute` runs it.
    #[tokio::test]
    async fn turn_rejects_whitespace_only_input() {
        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(Vec::new()),
        });
        let mut agent = blank_input_agent(model_provider);
        let err = agent
            .turn("   \n\t")
            .await
            .expect_err("whitespace-only turn must fail");
        assert_eq!(err.to_string(), BLANK_TURN_ERROR);
    }

    // ── model-fallback notice (silent downgrade surfacing) ──────────────

    fn fallback_info(
        requested_provider: &str,
        requested_model: &str,
        actual_provider: &str,
        actual_model: &str,
    ) -> zeroclaw_providers::reliable::ProviderFallbackInfo {
        zeroclaw_providers::reliable::ProviderFallbackInfo {
            requested_provider: requested_provider.into(),
            requested_model: requested_model.into(),
            actual_provider: actual_provider.into(),
            actual_model: actual_model.into(),
        }
    }

    #[tokio::test]
    async fn model_fallback_notice_appended_and_streamed_on_model_downgrade() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        // Same provider family, different model — the case the channels
        // orchestrator's family check suppresses; direct-turn surfaces must
        // still see it.
        let info = fallback_info("anthropic", "model-requested", "anthropic", "model-served");
        let out =
            Agent::append_model_fallback_notice("hello".to_string(), Some(&info), None, &tx).await;
        assert!(
            out.starts_with("hello\n\n"),
            "reply text must be preserved ahead of the notice: {out}"
        );
        assert!(
            out.contains("model-requested") && out.contains("model-served"),
            "notice must name both models: {out}"
        );
        match rx.try_recv() {
            Ok(TurnEvent::Chunk { delta }) => {
                assert!(
                    delta.contains("model-served"),
                    "streamed chunk must carry the notice for delta-only consumers: {delta}"
                );
            }
            other => panic!("expected a trailing Chunk carrying the notice, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn model_fallback_notice_skipped_for_pure_retry() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        // The resilient wrapper records retries too (attempt > 0 on the
        // primary entry); an identical requested/served pair is not a
        // downgrade and must stay silent.
        let info = fallback_info("anthropic", "same-model", "anthropic", "same-model");
        let out =
            Agent::append_model_fallback_notice("hello".to_string(), Some(&info), None, &tx).await;
        assert_eq!(out, "hello");
        assert!(rx.try_recv().is_err(), "no chunk for a retry");
    }

    #[tokio::test]
    async fn model_fallback_notice_absent_without_fallback_info() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let out = Agent::append_model_fallback_notice("hello".to_string(), None, None, &tx).await;
        assert_eq!(out, "hello");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn safeguard_notice_suppresses_generic_model_fallback_notice() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let info = fallback_info("anthropic", "requested-model", "openai", "served-model");
        let safeguard = zeroclaw_providers::SafeguardFallbackNotice {
            kind: zeroclaw_providers::SafeguardFallbackKind::ClientSide,
            requested_model: "requested-model".into(),
            served_model: "served-model".into(),
            category: None,
        };
        let out = Agent::append_model_fallback_notice(
            "hello".to_string(),
            Some(&info),
            Some(&safeguard),
            &tx,
        )
        .await;
        assert_eq!(out, "hello");
        assert!(rx.try_recv().is_err(), "no generic fallback chunk");
    }

    #[tokio::test]
    async fn server_side_safeguard_keeps_generic_model_fallback_notice() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        // Ordinary failure on model A moved the request to pinned model B;
        // Anthropic then served B's request with C. The safeguard notice
        // covers only B to C, so the generic A to B leg must stay visible.
        let info = fallback_info("anthropic", "model-a", "anthropic", "model-b");
        let safeguard = zeroclaw_providers::SafeguardFallbackNotice {
            kind: zeroclaw_providers::SafeguardFallbackKind::ServerSide,
            requested_model: "model-b".into(),
            served_model: "model-c".into(),
            category: None,
        };
        let out = Agent::append_model_fallback_notice(
            "hello".to_string(),
            Some(&info),
            Some(&safeguard),
            &tx,
        )
        .await;
        assert!(out.starts_with("hello\n\n"), "reply text preserved: {out}");
        assert!(
            out.contains("model-a") && out.contains("model-b"),
            "the ordinary leg must keep naming the original request: {out}"
        );
        assert!(
            !out.contains("model-c"),
            "the safeguard leg is rendered by the caller, not here: {out}"
        );
        match rx.try_recv() {
            Ok(TurnEvent::Chunk { delta }) => {
                assert!(
                    delta.contains("model-a"),
                    "streamed chunk carries the leg: {delta}"
                );
            }
            other => panic!("expected the generic notice chunk, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn direct_agent_turn_presents_one_safeguard_without_persisting_it() {
        let mut agent = blank_input_agent(Box::new(SafeguardNoticeProvider));
        let response = agent.turn("hello").await.expect("direct turn succeeds");

        assert_eq!(response.matches("Safety safeguards").count(), 1);
        assert!(response.contains("requested-model"));
        assert!(response.contains("served-model"));
        assert!(!response.contains("private-category"));
        let persisted = agent
            .history
            .iter()
            .rev()
            .find_map(|message| match message {
                ConversationMessage::Chat(message) if message.role == "assistant" => {
                    Some(message.content.as_str())
                }
                _ => None,
            })
            .expect("assistant response persisted");
        assert_eq!(persisted, "accepted response");
    }

    #[tokio::test]
    async fn direct_streamed_turn_returns_typed_safeguard_and_raw_transcript() {
        let mut agent = blank_input_agent(Box::new(SafeguardNoticeProvider));
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let outcome = agent
            .turn_streamed_with_steering_state("hello", tx, None, None)
            .await
            .expect("streamed turn succeeds");

        assert_eq!(outcome.response, "accepted response");
        let notice = outcome
            .safeguard_fallback
            .expect("accepted safeguard attribution");
        assert_eq!(notice.requested_model, "requested-model");
        assert_eq!(notice.served_model, "served-model");
        assert!(outcome.new_messages.iter().all(|message| match message {
            ConversationMessage::Chat(message) => !message.content.contains("Safety safeguards"),
            _ => true,
        }));
    }

    #[tokio::test]
    async fn direct_streaming_api_emits_one_display_notice_for_cli_and_acp() {
        let mut agent = blank_input_agent(Box::new(SafeguardNoticeProvider));
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let (response, messages) = agent
            .turn_streamed("hello", tx, None)
            .await
            .expect("streamed API succeeds");

        assert_eq!(response.matches("Safety safeguards").count(), 1);
        let mut streamed = String::new();
        while let Ok(event) = rx.try_recv() {
            if let TurnEvent::Chunk { delta } = event {
                streamed.push_str(&delta);
            }
        }
        assert_eq!(streamed.matches("Safety safeguards").count(), 1);
        assert!(messages.iter().all(|message| match message {
            ConversationMessage::Chat(message) => !message.content.contains("Safety safeguards"),
            _ => true,
        }));
    }

    #[tokio::test]
    async fn refusal_then_real_anthropic_server_fallback_reaches_publisher_once() {
        use wiremock::{Mock, MockServer, matchers::method};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "model": "served-c",
                    "content": [{"type": "text", "text": "accepted from c"}],
                    "stop_reason": "end_turn",
                    "usage": {
                        "input_tokens": 10,
                        "output_tokens": 5,
                        "iterations": [
                            {"type": "message"},
                            {"type": "fallback_message"}
                        ]
                    }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let anthropic =
            zeroclaw_providers::anthropic::AnthropicModelProvider::builder("candidate-b")
                .credential(Some("synthetic-key"))
                .base_url(&server.uri())
                .server_fallback_models(vec!["served-c".into()])
                .build();
        let reliable = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "test",
            vec![
                (
                    "candidate-a".into(),
                    Box::new(RefusingCandidateProvider { usage: None }) as Box<dyn ModelProvider>,
                ),
                (
                    "candidate-b".into(),
                    Box::new(NonStreamingAnthropicProvider { inner: anthropic })
                        as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );
        let mut agent = blank_input_agent(Box::new(reliable));
        agent.model_name = "requested-a".into();
        let (tx, _rx) = tokio::sync::mpsc::channel(16);

        let outcome = agent
            .turn_streamed_with_steering_state("hello", tx, None, None)
            .await
            .expect("candidate B and Anthropic server fallback C recover the turn");

        assert_eq!(outcome.response, "accepted from c");
        let notice = outcome
            .safeguard_fallback
            .as_ref()
            .expect("composed accepted-route attribution");
        assert_eq!(
            notice.kind,
            zeroclaw_providers::SafeguardFallbackKind::ClientAndServer
        );
        assert_eq!(notice.requested_model, "requested-a");
        assert_eq!(notice.served_model, "served-c");
        assert_eq!(notice.category.as_deref(), Some("private-category"));

        let display =
            crate::agent::append_safeguard_fallback_notice(outcome.response.clone(), Some(notice));
        assert_eq!(display.matches("Safety safeguards").count(), 1);
        assert!(display.contains("requested-a"));
        assert!(display.contains("served-c"));
        assert!(!display.contains("private-category"));
        assert!(outcome.new_messages.iter().all(|message| match message {
            ConversationMessage::Chat(message) => !message.content.contains("Safety safeguards"),
            _ => true,
        }));
        assert!(agent.history.iter().all(|message| match message {
            ConversationMessage::Chat(message) => !message.content.contains("Safety safeguards"),
            _ => true,
        }));
    }

    #[tokio::test]
    async fn rejected_empty_server_fallback_does_not_leak_into_normal_retry() {
        use wiremock::{Mock, MockServer, matchers::method};

        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(vec![
            serde_json::json!({
                "model": "served-c",
                "content": [],
                "stop_reason": "end_turn",
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 0,
                    "iterations": [{"type": "fallback_message"}]
                }
            }),
            serde_json::json!({
                "model": "requested-a",
                "content": [{"type": "text", "text": "normal retry"}],
                "stop_reason": "end_turn",
                "usage": {
                    "input_tokens": 11,
                    "output_tokens": 2,
                    "iterations": [{"type": "message"}]
                }
            }),
        ]);
        Mock::given(method("POST"))
            .respond_with(SequencedAnthropicResponder {
                calls: Arc::clone(&calls),
                bodies,
            })
            .expect(2)
            .mount(&server)
            .await;
        let anthropic =
            zeroclaw_providers::anthropic::AnthropicModelProvider::builder("candidate-b")
                .credential(Some("synthetic-key"))
                .base_url(&server.uri())
                .server_fallback_models(vec!["served-c".into()])
                .build();
        let reliable = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "test",
            vec![(
                "candidate-b".into(),
                Box::new(NonStreamingAnthropicProvider { inner: anthropic })
                    as Box<dyn ModelProvider>,
            )],
            1,
            1,
        );
        let mut agent = blank_input_agent(Box::new(reliable));
        agent.model_name = "requested-a".into();
        let (tx, _rx) = tokio::sync::mpsc::channel(16);

        let outcome = agent
            .turn_streamed_with_steering_state("hello", tx, None, None)
            .await
            .expect("normal retry is accepted");

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(outcome.response, "normal retry");
        assert!(
            outcome.safeguard_fallback.is_none(),
            "rejected server-fallback attribution must be cleared before retry"
        );
        assert!(outcome.new_messages.iter().all(|message| match message {
            ConversationMessage::Chat(message) => !message.content.contains("served-c"),
            _ => true,
        }));
    }

    /// One accepted native response served by Anthropic's server fallback C.
    async fn served_by_c_anthropic_server() -> wiremock::MockServer {
        use wiremock::{Mock, MockServer, matchers::method};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "model": "served-c",
                    "content": [{"type": "text", "text": "accepted from c"}],
                    "stop_reason": "end_turn",
                    "usage": {
                        "input_tokens": 10,
                        "output_tokens": 5,
                        "iterations": [
                            {"type": "message"},
                            {"type": "fallback_message"}
                        ]
                    }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    /// Candidate A fails with an ordinary 503, Reliable advances to candidate
    /// B (the real Anthropic client), and Anthropic serves B's request with C.
    fn ordinary_failure_then_server_fallback_reliable(
        server_uri: &str,
    ) -> zeroclaw_providers::reliable::ReliableModelProvider {
        let anthropic =
            zeroclaw_providers::anthropic::AnthropicModelProvider::builder("candidate-b")
                .credential(Some("synthetic-key"))
                .base_url(server_uri)
                .server_fallback_models(vec!["served-c".into()])
                .build();
        zeroclaw_providers::reliable::ReliableModelProvider::new(
            "test",
            vec![
                (
                    "candidate-a".into(),
                    Box::new(UnavailableCandidateProvider) as Box<dyn ModelProvider>,
                ),
                (
                    "candidate-b".into(),
                    Box::new(NonStreamingAnthropicProvider { inner: anthropic })
                        as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        )
    }

    fn last_assistant_content(messages: &[ConversationMessage]) -> Option<&str> {
        messages.iter().rev().find_map(|message| match message {
            ConversationMessage::Chat(message) if message.role == "assistant" => {
                Some(message.content.as_str())
            }
            _ => None,
        })
    }

    #[tokio::test]
    async fn ordinary_failure_then_real_anthropic_server_fallback_keeps_original_request_visible() {
        let server = served_by_c_anthropic_server().await;
        let mut agent = blank_input_agent(Box::new(
            ordinary_failure_then_server_fallback_reliable(&server.uri()),
        ));
        agent.model_name = "requested-a".into();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);

        let outcome = agent
            .turn_streamed_with_steering_state("hello", tx, None, None)
            .await
            .expect("candidate B and Anthropic server fallback C recover the turn");

        let notice = outcome
            .safeguard_fallback
            .as_ref()
            .expect("server-side attribution for the accepted attempt");
        assert_eq!(
            notice.kind,
            zeroclaw_providers::SafeguardFallbackKind::ServerSide,
            "an ordinary 503 is not a refusal-triggered client recovery"
        );
        assert_eq!(notice.requested_model, "requested-a");
        assert_eq!(notice.served_model, "served-c");

        // The ordinary A to B leg is delivered as the generic notice, both in
        // the returned text and as a streamed chunk, so the original route is
        // not erased by the safeguard notice.
        assert!(
            outcome.response.starts_with("accepted from c\n\n"),
            "reply text precedes the route notices: {}",
            outcome.response
        );
        assert!(
            outcome.response.contains("candidate-a") && outcome.response.contains("candidate-b"),
            "the ordinary leg must name the original route: {}",
            outcome.response
        );
        let mut streamed = String::new();
        while let Ok(event) = rx.try_recv() {
            if let TurnEvent::Chunk { delta } = event {
                streamed.push_str(&delta);
            }
        }
        assert!(
            streamed.contains("candidate-a"),
            "delta-only consumers must also receive the ordinary leg: {streamed}"
        );

        let display =
            crate::agent::append_safeguard_fallback_notice(outcome.response.clone(), Some(notice));
        assert_eq!(display.matches("Safety safeguards").count(), 1);
        assert!(display.contains("served-c"));
        assert!(
            display.find("candidate-a") < display.find("Safety safeguards"),
            "the ordinary leg precedes the safety leg: {display}"
        );
        assert!(
            !display.contains("fallback chain"),
            "the client leg was an ordinary failure, not a refusal chain: {display}"
        );
        assert_eq!(
            last_assistant_content(&outcome.new_messages),
            Some("accepted from c"),
            "persisted content stays undecorated"
        );
        assert_eq!(
            last_assistant_content(&agent.history),
            Some("accepted from c")
        );
    }

    #[tokio::test]
    async fn ordinary_failure_then_server_fallback_direct_turn_renders_both_legs_once() {
        let server = served_by_c_anthropic_server().await;
        let mut agent = blank_input_agent(Box::new(
            ordinary_failure_then_server_fallback_reliable(&server.uri()),
        ));
        agent.model_name = "requested-a".into();

        let response = agent
            .turn("hello")
            .await
            .expect("candidate B and Anthropic server fallback C recover the turn");

        assert!(
            response.starts_with("accepted from c\n\n"),
            "reply text precedes the route notices: {response}"
        );
        assert!(
            response.contains("candidate-a"),
            "the ordinary leg must keep the original request visible: {response}"
        );
        assert_eq!(response.matches("Safety safeguards").count(), 1);
        assert!(response.contains("served-c"));
        assert!(
            response.find("candidate-a") < response.find("Safety safeguards"),
            "the ordinary leg precedes the safety leg: {response}"
        );
        assert!(!response.contains("fallback chain"));
        assert_eq!(
            last_assistant_content(&agent.history),
            Some("accepted from c"),
            "persisted content stays undecorated"
        );
    }

    #[tokio::test]
    async fn exhausted_refusal_with_billed_usage_delivers_safety_guidance() {
        let reliable = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "test",
            vec![(
                "candidate-a".into(),
                Box::new(RefusingCandidateProvider {
                    usage: Some(zeroclaw_providers::traits::TokenUsage {
                        input_tokens: Some(7),
                        output_tokens: Some(3),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                    }),
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let mut agent = blank_input_agent(Box::new(reliable));
        agent.model_name = "requested-a".into();

        let error = agent
            .turn("hello")
            .await
            .expect_err("an unrescued refusal fails the turn");

        let usage = zeroclaw_providers::rejected_attempt_usage_from_error(&error)
            .expect("billed refusal usage survives the terminal error");
        assert_eq!(usage.input_tokens, Some(7));
        assert_eq!(usage.output_tokens, Some(3));
        assert!(
            error
                .downcast_ref::<zeroclaw_providers::AnthropicRefusalError>()
                .is_none(),
            "production shape keeps the refusal beneath Reliable's envelopes: {error:#}"
        );

        let message = crate::agent::terminal_completion_error_message(&error, None)
            .expect("an exhausted refusal projects a user-facing message");
        assert_eq!(
            message,
            crate::i18n::get_required_cli_string("cli-agent-error-provider-refusal")
        );
        assert!(message.contains("safety system"), "{message}");
        assert!(!message.contains("private-category"));
        assert!(
            zeroclaw_providers::reliable::transient_error_hint(&error)
                .is_some_and(|hint| hint.contains("safety system")),
            "the channel hint fallback must also see the refusal"
        );
    }

    #[test]
    fn fallback_notice_fluent_key_stays_localized_without_new_keys() {
        let args = [
            ("requested_model", "requested-model"),
            ("requested_provider", "primary"),
            ("actual_model", "served-model"),
            ("actual_provider", "fallback"),
        ];
        let english =
            crate::i18n::get_english_cli_string_with_args("turn-model-fallback-notice", &args);
        let french = crate::i18n::get_disk_override_cli_string_for_test(
            "fr",
            include_str!("../../../zeroclaw-i18n/locales/fr/cli.ftl"),
            "turn-model-fallback-notice",
            &args,
        );

        assert_ne!(french, "{turn-model-fallback-notice}");
        assert_ne!(french, english, "French must not fall back to English");
        for (_, value) in args {
            assert!(
                french.contains(value),
                "localized fallback notice lost {value}"
            );
        }
    }

    #[derive(Clone, Copy)]
    enum RuntimeStreamPlan {
        Unsupported,
        Text(&'static str),
        EmptyWithUsage,
        Error,
    }

    struct RuntimeStreamingProbeProvider {
        stream: RuntimeStreamPlan,
        chat_text: Option<&'static str>,
    }

    #[async_trait]
    impl ModelProvider for RuntimeStreamingProbeProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok(self.chat_text.unwrap_or("ok").to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            let Some(text) = self.chat_text else {
                anyhow::bail!("chat path must not be used for this probe");
            };
            Ok(zeroclaw_providers::ChatResponse {
                text: Some(text.to_string()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            })
        }

        fn supports_streaming(&self) -> bool {
            !matches!(self.stream, RuntimeStreamPlan::Unsupported)
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: zeroclaw_providers::traits::StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_providers::traits::StreamResult<zeroclaw_providers::traits::StreamEvent>,
        > {
            use futures_util::StreamExt as _;

            match self.stream {
                RuntimeStreamPlan::Unsupported => futures_util::stream::empty().boxed(),
                RuntimeStreamPlan::Text(text) => futures_util::stream::iter(vec![
                    Ok(zeroclaw_providers::traits::StreamEvent::TextDelta(
                        zeroclaw_providers::traits::StreamChunk::delta(text),
                    )),
                    Ok(zeroclaw_providers::traits::StreamEvent::Final),
                ])
                .boxed(),
                RuntimeStreamPlan::EmptyWithUsage => futures_util::stream::iter(vec![
                    Ok(zeroclaw_providers::traits::StreamEvent::Usage(
                        zeroclaw_providers::traits::TokenUsage {
                            input_tokens: Some(13),
                            output_tokens: Some(7),
                            cached_input_tokens: None,
                            cache_creation_input_tokens: None,
                        },
                    )),
                    Ok(zeroclaw_providers::traits::StreamEvent::Final),
                ])
                .boxed(),
                RuntimeStreamPlan::Error => futures_util::stream::iter(vec![Err(
                    zeroclaw_providers::traits::StreamError::ModelProvider(
                        "stream failed before output".into(),
                    ),
                )])
                .boxed(),
            }
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for RuntimeStreamingProbeProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "RuntimeStreamingProbeProvider"
        }
    }

    fn streaming_probe_reliable_provider(
        primary: RuntimeStreamingProbeProvider,
        fallback: RuntimeStreamingProbeProvider,
    ) -> zeroclaw_providers::reliable::ReliableModelProvider {
        zeroclaw_providers::reliable::ReliableModelProvider::new(
            "test",
            vec![
                (
                    "provider-requested".to_string(),
                    Box::new(primary) as Box<dyn ModelProvider>,
                ),
                (
                    "provider-served".to_string(),
                    Box::new(fallback) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        )
    }

    /// End-to-end: a resilient wrapper that fails over to a second entry
    /// mid-turn must surface the downgrade in BOTH the returned response and
    /// the event stream.
    #[tokio::test]
    async fn streamed_turn_surfaces_provider_fallback_notice() {
        struct FailingModelProvider;
        #[async_trait]
        impl ModelProvider for FailingModelProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> Result<String> {
                anyhow::bail!("primary provider is down")
            }
            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> Result<zeroclaw_providers::ChatResponse> {
                anyhow::bail!("primary provider is down")
            }
        }
        impl ::zeroclaw_api::attribution::Attributable for FailingModelProvider {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "FailingModelProvider"
            }
        }

        let reliable = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "test",
            vec![
                (
                    "provider-requested".to_string(),
                    Box::new(FailingModelProvider) as Box<dyn ModelProvider>,
                ),
                (
                    "provider-served".to_string(),
                    Box::new(MockModelProvider {
                        responses: Mutex::new(Vec::new()),
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            50,
        );

        let mut agent = blank_input_agent(Box::new(reliable));
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let outcome = agent
            .turn_streamed_with_steering_state("hello", tx, None, None)
            .await
            .expect("turn must succeed via the fallback entry");

        assert!(
            outcome.response.contains("provider-served")
                && outcome.response.contains("provider-requested"),
            "final response must carry the fallback notice: {}",
            outcome.response
        );

        let mut chunk_carried_notice = false;
        while let Ok(event) = rx.try_recv() {
            if let TurnEvent::Chunk { delta } = event
                && delta.contains("provider-served")
            {
                chunk_carried_notice = true;
            }
        }
        assert!(
            chunk_carried_notice,
            "the notice must also be streamed for delta-only consumers (ZeroCode)"
        );
    }

    #[tokio::test]
    async fn streamed_turn_surfaces_streaming_provider_fallback_notice() {
        let reliable = streaming_probe_reliable_provider(
            RuntimeStreamingProbeProvider {
                stream: RuntimeStreamPlan::Unsupported,
                chat_text: None,
            },
            RuntimeStreamingProbeProvider {
                stream: RuntimeStreamPlan::Text("streamed fallback"),
                chat_text: None,
            },
        );

        let mut agent = blank_input_agent(Box::new(reliable));
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let outcome = agent
            .turn_streamed_with_steering_state("hello", tx, None, None)
            .await
            .expect("turn must succeed via the streaming fallback entry");

        assert!(
            outcome.response.contains("streamed fallback")
                && outcome.response.contains("provider-served"),
            "final response must include streamed text and fallback notice: {}",
            outcome.response
        );

        let mut streamed = String::new();
        while let Ok(event) = rx.try_recv() {
            if let TurnEvent::Chunk { delta } = event {
                streamed.push_str(&delta);
            }
        }
        assert!(
            streamed.contains("streamed fallback") && streamed.contains("provider-served"),
            "streamed chunks must include the live fallback output and notice: {streamed}"
        );
    }

    #[tokio::test]
    async fn streamed_turn_does_not_surface_stale_record_after_stream_error() {
        let reliable = streaming_probe_reliable_provider(
            RuntimeStreamingProbeProvider {
                stream: RuntimeStreamPlan::Unsupported,
                chat_text: Some("primary final"),
            },
            RuntimeStreamingProbeProvider {
                stream: RuntimeStreamPlan::Error,
                chat_text: None,
            },
        );

        let mut agent = blank_input_agent(Box::new(reliable));
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        let outcome = agent
            .turn_streamed_with_steering_state("hello", tx, None, None)
            .await
            .expect("pre-output stream error must fall back to primary chat");

        assert_eq!(
            outcome.response, "primary final",
            "failed fallback streams must not leave stale fallback notice state"
        );
    }

    /// A billed fallback stream is only a transport candidate. If its final
    /// response is semantically empty and Reliable recovers to primary chat,
    /// neither the Agent result nor its chunks may retain the fallback notice.
    #[tokio::test]
    async fn streamed_empty_fallback_recovery_does_not_leak_a_provider_notice() {
        let reliable = streaming_probe_reliable_provider(
            RuntimeStreamingProbeProvider {
                stream: RuntimeStreamPlan::Unsupported,
                chat_text: Some("primary recovery"),
            },
            RuntimeStreamingProbeProvider {
                stream: RuntimeStreamPlan::EmptyWithUsage,
                chat_text: None,
            },
        );

        let mut agent = blank_input_agent(Box::new(reliable));
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let outcome = agent
            .turn_streamed_with_steering_state("hello", tx, None, None)
            .await
            .expect("primary recovery must succeed after an empty fallback stream");

        assert_eq!(outcome.response, "primary recovery");
        let mut chunks = String::new();
        while let Ok(TurnEvent::Chunk { delta }) = rx.try_recv() {
            chunks.push_str(&delta);
        }
        assert!(
            !chunks.contains("provider-served") && !chunks.contains("provider-requested"),
            "rejected fallback must not leak its notice into streamed chunks: {chunks}"
        );
    }

    /// A tool-call response is accepted for this iteration, but its recovery
    /// record must be replaced by the route of the final accepted answer.
    #[tokio::test]
    async fn tool_call_then_final_fallback_surfaces_exactly_one_final_notice() {
        let reliable = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".to_string(),
                    Box::new(ToolThenFailingModelProvider {
                        calls: std::sync::atomic::AtomicUsize::new(0),
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "fallback".to_string(),
                    Box::new(MockModelProvider {
                        responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                            text: Some("fallback final".to_string()),
                            tool_calls: vec![],
                            usage: None,
                            reasoning_content: None,
                        }]),
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            0,
        );
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let memory: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("test memory must initialize"),
        );
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(Box::new(reliable))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(memory)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("test agent must initialize");

        let response = agent.turn("run the tool").await.expect("turn must recover");
        assert_eq!(
            response.matches("fallback").count(),
            2,
            "final text plus one notice"
        );
        assert!(
            response.contains("primary"),
            "notice identifies the requested route"
        );
    }

    #[tokio::test]
    async fn fallback_tool_call_then_primary_final_clears_the_stale_notice() {
        struct PrimaryFailsOnceThenFinal(std::sync::atomic::AtomicUsize);
        struct FallbackToolCall;

        macro_rules! attributable {
            ($type:ty, $alias:literal) => {
                impl ::zeroclaw_api::attribution::Attributable for $type {
                    fn role(&self) -> ::zeroclaw_api::attribution::Role {
                        ::zeroclaw_api::attribution::Role::Provider(
                            ::zeroclaw_api::attribution::ProviderKind::Model(
                                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                            ),
                        )
                    }
                    fn alias(&self) -> &str {
                        $alias
                    }
                }
            };
        }
        attributable!(PrimaryFailsOnceThenFinal, "PrimaryFailsOnceThenFinal");
        attributable!(FallbackToolCall, "FallbackToolCall");

        #[async_trait]
        impl ModelProvider for PrimaryFailsOnceThenFinal {
            async fn chat_with_system(
                &self,
                _: Option<&str>,
                _: &str,
                _: &str,
                _: Option<f64>,
            ) -> Result<String> {
                Ok("unused".into())
            }
            async fn chat(
                &self,
                _: ChatRequest<'_>,
                _: &str,
                _: Option<f64>,
            ) -> Result<zeroclaw_providers::ChatResponse> {
                if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    anyhow::bail!("primary unavailable for first tool request");
                }
                Ok(zeroclaw_providers::ChatResponse {
                    text: Some("primary final".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                })
            }
        }
        #[async_trait]
        impl ModelProvider for FallbackToolCall {
            async fn chat_with_system(
                &self,
                _: Option<&str>,
                _: &str,
                _: &str,
                _: Option<f64>,
            ) -> Result<String> {
                Ok("unused".into())
            }
            async fn chat(
                &self,
                _: ChatRequest<'_>,
                _: &str,
                _: Option<f64>,
            ) -> Result<zeroclaw_providers::ChatResponse> {
                Ok(zeroclaw_providers::ChatResponse {
                    text: Some("tool request".into()),
                    tool_calls: vec![zeroclaw_providers::ToolCall {
                        id: "fallback-tool".into(),
                        name: "echo".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                    usage: None,
                    reasoning_content: None,
                })
            }
        }

        let reliable = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(PrimaryFailsOnceThenFinal(
                        std::sync::atomic::AtomicUsize::new(0),
                    )) as Box<dyn ModelProvider>,
                ),
                (
                    "fallback".into(),
                    Box::new(FallbackToolCall) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            0,
        );
        let mut agent = Agent::builder()
            .model_provider(Box::new(reliable))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(Arc::from(
                zeroclaw_memory::create_memory(
                    &zeroclaw_config::schema::MemoryConfig {
                        backend: "none".into(),
                        ..Default::default()
                    },
                    std::path::Path::new("/tmp"),
                    None,
                )
                .expect("test memory must initialize"),
            ))
            .observer(Arc::from(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("test agent must initialize");

        assert_eq!(
            agent.turn("run the tool").await.expect("turn must recover"),
            "primary final"
        );
    }

    #[tokio::test]
    async fn turn_streamed_rejects_blank_input() {
        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(Vec::new()),
        });
        let mut agent = blank_input_agent(model_provider);
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(8);
        let err = agent
            .turn_streamed("", event_tx, None)
            .await
            .expect_err("blank streamed turn must fail");
        assert_eq!(err.to_string(), BLANK_TURN_ERROR);
    }

    #[tokio::test]
    async fn turn_streamed_rejects_whitespace_only_input() {
        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(Vec::new()),
        });
        let mut agent = blank_input_agent(model_provider);
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(8);
        let err = agent
            .turn_streamed("  \n", event_tx, None)
            .await
            .expect_err("whitespace-only streamed turn must fail");
        assert_eq!(err.to_string(), BLANK_TURN_ERROR);
    }

    struct ModelCaptureModelProvider {
        responses: Mutex<Vec<zeroclaw_providers::ChatResponse>>,
        seen_models: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl ModelProvider for ModelCaptureModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("ok".into())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            self.seen_models.lock().push(model.to_string());
            let mut guard = self.responses.lock();
            if guard.is_empty() {
                return Ok(zeroclaw_providers::ChatResponse {
                    text: Some("done".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                });
            }
            Ok(guard.remove(0))
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for ModelCaptureModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "ModelCaptureModelProvider"
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct EffortRoutingProbe {
        model: String,
        local_allowed: bool,
        cloud_allowed: bool,
    }

    struct EffortRoutingProbeProvider {
        observations: Arc<Mutex<Vec<EffortRoutingProbe>>>,
    }

    #[async_trait]
    impl ModelProvider for EffortRoutingProbeProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("done".into())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            self.observations.lock().push(EffortRoutingProbe {
                model: model.to_string(),
                local_allowed: zeroclaw_providers::reliable::provider_ref_allowed_for_turn(
                    "custom.local",
                ),
                cloud_allowed: zeroclaw_providers::reliable::provider_ref_allowed_for_turn(
                    "custom.cloud",
                ),
            });
            Ok(zeroclaw_providers::ChatResponse {
                text: Some("done".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            })
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for EffortRoutingProbeProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "EffortRoutingProbeProvider"
        }
    }

    fn effort_routing_test_agent(
        cloud_escalation: zeroclaw_config::scattered_types::CloudEscalationPolicy,
        routes: Vec<zeroclaw_config::schema::ModelRouteConfig>,
    ) -> (Agent, Arc<Mutex<Vec<EffortRoutingProbe>>>) {
        let observations = Arc::new(Mutex::new(Vec::new()));
        let agent = effort_routing_test_agent_with_provider(
            cloud_escalation,
            routes,
            Box::new(EffortRoutingProbeProvider {
                observations: Arc::clone(&observations),
            }),
            Vec::new(),
        );
        (agent, observations)
    }

    fn effort_routing_test_agent_with_provider(
        cloud_escalation: zeroclaw_config::scattered_types::CloudEscalationPolicy,
        routes: Vec<zeroclaw_config::schema::ModelRouteConfig>,
        provider: Box<dyn ModelProvider>,
        tools: Vec<Box<dyn Tool>>,
    ) -> Agent {
        let policy = zeroclaw_config::scattered_types::EffortRoutingConfig {
            local_hint: "local".into(),
            cloud_hint: "cloud".into(),
            cloud_escalation,
        };
        let mut config = zeroclaw_config::schema::Config {
            model_routes: routes.clone(),
            ..Default::default()
        };
        config.runtime_profiles.insert(
            "effort".into(),
            zeroclaw_config::schema::RuntimeProfileConfig {
                effort_routing: Some(policy),
                ..Default::default()
            },
        );
        config.agents.insert(
            "effort-agent".into(),
            zeroclaw_config::schema::AliasedAgentConfig {
                runtime_profile: "effort".into(),
                ..Default::default()
            },
        );
        let agent_config = config
            .resolved_agent_config("effort-agent")
            .expect("effort agent must resolve");
        let resolver_routes = routes
            .iter()
            .map(|route| {
                (
                    route.hint.clone(),
                    zeroclaw_providers::router::Route {
                        provider_name: route.model_provider.clone(),
                        model: route.model.clone(),
                    },
                )
            })
            .collect();
        let route_resolver = Arc::new(zeroclaw_providers::router::ModelRouteResolver::new(
            resolver_routes,
            "custom.local".into(),
            "base-model".into(),
        ));
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..Default::default()
        };
        let memory: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed"),
        );
        let config = Arc::new(config);
        Agent::builder()
            .model_provider(provider)
            .model_provider_name("custom.local".into())
            .model_name("base-model".into())
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                tools,
            ))
            .memory(memory)
            .observer(Arc::from(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .agent_alias("effort-agent".into())
            .config(agent_config)
            .model_route_resolver(route_resolver)
            .provider_switch_config(ProviderSwitchConfig {
                config: Some(config),
                live_config: None,
                live: None,
            })
            .build()
            .expect("effort routing test agent must build")
    }

    fn effort_routing_test_routes() -> Vec<zeroclaw_config::schema::ModelRouteConfig> {
        vec![
            zeroclaw_config::schema::ModelRouteConfig {
                hint: "local".into(),
                model_provider: "custom.local".into(),
                model: "local-model".into(),
                api_key: None,
            },
            zeroclaw_config::schema::ModelRouteConfig {
                hint: "cloud".into(),
                model_provider: "custom.cloud".into(),
                model: "cloud-model".into(),
                api_key: None,
            },
        ]
    }

    struct TranscriptCaptureModelProvider {
        alias: String,
        responses: Mutex<Vec<zeroclaw_providers::ChatResponse>>,
        seen_messages: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
    }

    #[async_trait]
    impl ModelProvider for TranscriptCaptureModelProvider {
        fn has_stable_request_identity(&self, _model: &str) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("ok".into())
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            self.seen_messages.lock().push(request.messages.to_vec());
            let mut responses = self.responses.lock();
            if responses.is_empty() {
                return Ok(zeroclaw_providers::ChatResponse {
                    text: Some("done".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                });
            }
            Ok(responses.remove(0))
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for TranscriptCaptureModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            &self.alias
        }
    }

    struct AlwaysFailModelProvider {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModelProvider for AlwaysFailModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("synthetic primary failure")
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for AlwaysFailModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "always-fail"
        }
    }

    struct CountingAnswerModelProvider {
        calls: Arc<AtomicUsize>,
        answer: String,
    }

    struct ContextWindowModelProvider {
        calls: Arc<AtomicUsize>,
        answer: String,
        reject_full_context: bool,
    }

    #[async_trait]
    impl ModelProvider for ContextWindowModelProvider {
        fn has_stable_request_identity(&self, _model: &str) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            unreachable!("response-cache regression uses the structured chat path")
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.reject_full_context && request.messages.len() > 2 {
                anyhow::bail!("input exceeds the context window of this model")
            }
            Ok(zeroclaw_providers::ChatResponse {
                text: Some(self.answer.clone()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            })
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for ContextWindowModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "context-window-provider"
        }
    }

    #[async_trait]
    impl ModelProvider for CountingAnswerModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.answer.clone())
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for CountingAnswerModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "counting-answer"
        }
    }

    struct CountingSafeguardModelProvider {
        calls: Arc<AtomicUsize>,
        answer: String,
    }

    #[async_trait]
    impl ModelProvider for CountingSafeguardModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            zeroclaw_providers::commit_safeguard_fallback(Some(
                zeroclaw_providers::SafeguardFallbackNotice {
                    kind: zeroclaw_providers::SafeguardFallbackKind::ServerSide,
                    requested_model: "claude-sonnet-4-6".to_string(),
                    served_model: "server-fallback-model".to_string(),
                    category: None,
                },
            ));
            Ok(self.answer.clone())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            zeroclaw_providers::commit_safeguard_fallback(Some(
                zeroclaw_providers::SafeguardFallbackNotice {
                    kind: zeroclaw_providers::SafeguardFallbackKind::ServerSide,
                    requested_model: "claude-sonnet-4-6".to_string(),
                    served_model: "server-fallback-model".to_string(),
                    category: None,
                },
            ));
            Ok(zeroclaw_providers::ChatResponse {
                text: Some(self.answer.clone()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            })
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: zeroclaw_providers::traits::StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_api::model_provider::StreamResult<zeroclaw_api::model_provider::StreamEvent>,
        > {
            self.calls.fetch_add(1, Ordering::SeqCst);
            zeroclaw_providers::commit_safeguard_fallback(Some(
                zeroclaw_providers::SafeguardFallbackNotice {
                    kind: zeroclaw_providers::SafeguardFallbackKind::ServerSide,
                    requested_model: "claude-sonnet-4-6".to_string(),
                    served_model: "server-fallback-model".to_string(),
                    category: None,
                },
            ));
            let delta = self.answer.clone();
            Box::pin(futures_util::stream::iter(vec![
                Ok(zeroclaw_api::model_provider::StreamEvent::TextDelta(
                    zeroclaw_api::model_provider::StreamChunk::delta(delta),
                )),
                Ok(zeroclaw_api::model_provider::StreamEvent::Final),
            ]))
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for CountingSafeguardModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Anthropic,
                ),
            )
        }

        fn alias(&self) -> &str {
            "counting-safeguard"
        }
    }

    struct CancellingBeforeLlmHook;

    #[async_trait]
    impl crate::hooks::HookHandler for CancellingBeforeLlmHook {
        fn name(&self) -> &str {
            "cancel-before-llm"
        }

        async fn before_llm_call(
            &self,
            _messages: &mut Vec<ChatMessage>,
            _model: &mut String,
        ) -> crate::hooks::HookResult<()> {
            crate::hooks::HookResult::Cancel("blocked by request policy".into())
        }
    }

    type CapturedLlmInputs = Arc<Mutex<Vec<(Vec<ChatMessage>, String)>>>;

    struct MutatingBeforeLlmHook {
        seen_inputs: CapturedLlmInputs,
    }

    #[async_trait]
    impl crate::hooks::HookHandler for MutatingBeforeLlmHook {
        fn name(&self) -> &str {
            "mutate-before-llm"
        }

        async fn before_llm_call(
            &self,
            messages: &mut Vec<ChatMessage>,
            model: &mut String,
        ) -> crate::hooks::HookResult<()> {
            let last_user = messages
                .iter_mut()
                .rev()
                .find(|message| message.role == "user")
                .expect("request must contain the current user message");
            last_user.content = "hook-only provider request".into();
            *model = "hook-selected-model".into();
            crate::hooks::HookResult::Continue(())
        }

        async fn on_llm_input(&self, messages: &[ChatMessage], model: &str) {
            self.seen_inputs
                .lock()
                .push((messages.to_vec(), model.to_string()));
        }
    }

    struct SelectingBeforeLlmHook {
        model: String,
        system_suffix: Option<String>,
    }

    struct UnchangedBeforeLlmHook;

    #[async_trait]
    impl crate::hooks::HookHandler for UnchangedBeforeLlmHook {
        fn name(&self) -> &str {
            "unchanged-before-llm"
        }

        async fn before_llm_call(
            &self,
            _messages: &mut Vec<ChatMessage>,
            _model: &mut String,
        ) -> crate::hooks::HookResult<()> {
            crate::hooks::HookResult::Continue(())
        }
    }

    #[async_trait]
    impl crate::hooks::HookHandler for SelectingBeforeLlmHook {
        fn name(&self) -> &str {
            "select-before-llm"
        }

        async fn before_llm_call(
            &self,
            messages: &mut Vec<ChatMessage>,
            model: &mut String,
        ) -> crate::hooks::HookResult<()> {
            if let Some(suffix) = &self.system_suffix
                && let Some(system) = messages.iter_mut().find(|message| message.role == "system")
            {
                system.content.push_str(suffix);
            }
            *model = self.model.clone();
            crate::hooks::HookResult::Continue(())
        }
    }

    type CapturedToolProtocolRequests = Arc<Mutex<Vec<(String, bool, Vec<ChatMessage>)>>>;

    struct HookProtocolCaptureProvider {
        supports_native: bool,
        requests: CapturedToolProtocolRequests,
    }

    #[async_trait]
    impl ModelProvider for HookProtocolCaptureProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("unexpected legacy request".into())
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            self.requests.lock().push((
                model.to_string(),
                request.tools.is_some(),
                request.messages.to_vec(),
            ));
            Ok(zeroclaw_providers::ChatResponse {
                text: Some("routed response".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            })
        }

        fn supports_native_tools(&self) -> bool {
            self.supports_native
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for HookProtocolCaptureProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "HookProtocolCaptureProvider"
        }
    }

    struct StreamingSteeringModelProvider {
        seen_messages: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
        call_count: AtomicUsize,
        fail_on_call: Option<usize>,
        fail_chat_on_call: Option<usize>,
        fail_after_delta_on_call: Option<usize>,
        delay_chat_on_call: Option<usize>,
    }

    #[async_trait]
    impl ModelProvider for StreamingSteeringModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("ok".into())
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            let call = self.call_count.fetch_add(1, Ordering::SeqCst) + 1;
            self.seen_messages.lock().push(request.messages.to_vec());
            if self.delay_chat_on_call == Some(call) {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            }
            if self.fail_on_call == Some(call) {
                anyhow::bail!("synthetic provider failure on call {call}");
            }
            if self.fail_chat_on_call == Some(call) {
                anyhow::bail!("synthetic chat failure on call {call}");
            }
            if self.fail_after_delta_on_call == Some(call) {
                anyhow::bail!("synthetic provider failure after delta on call {call}");
            }
            Ok(zeroclaw_providers::ChatResponse {
                text: Some(if call == 1 { "draft" } else { "final" }.into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            })
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: zeroclaw_providers::traits::StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_providers::traits::StreamResult<zeroclaw_providers::traits::StreamEvent>,
        > {
            use futures_util::StreamExt as _;

            let call = self.call_count.fetch_add(1, Ordering::SeqCst) + 1;
            self.seen_messages.lock().push(request.messages.to_vec());
            let should_fail = self.fail_on_call == Some(call);
            let should_fail_after_delta = self.fail_after_delta_on_call == Some(call);
            let delta = if call == 1 { "draft" } else { "final" }.to_string();
            futures_util::stream::unfold(0, move |step| {
                let delta = delta.clone();
                async move {
                    match step {
                        0 if should_fail => Some((
                            Err(zeroclaw_providers::traits::StreamError::ModelProvider(
                                "synthetic provider failure".into(),
                            )),
                            1,
                        )),
                        0 => Some((
                            Ok(zeroclaw_providers::traits::StreamEvent::TextDelta(
                                zeroclaw_providers::traits::StreamChunk {
                                    delta,
                                    is_final: false,
                                    reasoning: None,
                                    token_count: 0,
                                },
                            )),
                            1,
                        )),
                        1 if should_fail_after_delta => Some((
                            Err(zeroclaw_providers::traits::StreamError::ModelProvider(
                                "synthetic provider failure after delta".into(),
                            )),
                            2,
                        )),
                        1 => {
                            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                            Some((Ok(zeroclaw_providers::traits::StreamEvent::Final), 2))
                        }
                        _ => None,
                    }
                }
            })
            .boxed()
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for StreamingSteeringModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "StreamingSteeringModelProvider"
        }
    }

    struct GatedFinalCompletionProvider {
        calls: Arc<AtomicUsize>,
        started: tokio::sync::mpsc::Sender<()>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl ModelProvider for GatedFinalCompletionProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("root-final".into())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.started
                .send(())
                .await
                .expect("final-completion test should still be observing the provider");
            self.release.notified().await;
            Ok(zeroclaw_providers::ChatResponse {
                text: Some("root-final".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            })
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for GatedFinalCompletionProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "GatedFinalCompletionProvider"
        }
    }

    #[derive(Default)]
    struct CapturingObserver {
        events: parking_lot::Mutex<Vec<ObserverEvent>>,
    }

    fn fixed_response_cache_turn_datetime() -> chrono::DateTime<chrono::Local> {
        chrono::Local
            .with_ymd_and_hms(2026, 6, 25, 12, 0, 0)
            .single()
            .expect("fixed local test timestamp")
    }

    impl Observer for CapturingObserver {
        fn record_event(&self, event: &ObserverEvent) {
            self.events.lock().push(event.clone());
        }
        fn record_metric(&self, _metric: &ObserverMetric) {}
        fn name(&self) -> &str {
            "capturing"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn flush(&self) {}
    }

    struct MultimodalCaptureProvider {
        seen_user_messages: Arc<Mutex<Vec<String>>>,
        streamed: bool,
    }

    #[async_trait]
    impl ModelProvider for MultimodalCaptureProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("ok".into())
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            if let Some(message) = request.messages.iter().rfind(|msg| msg.role == "user") {
                self.seen_user_messages.lock().push(message.content.clone());
            }
            Ok(zeroclaw_providers::ChatResponse {
                text: Some("done".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            })
        }

        fn stream_chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: zeroclaw_providers::traits::StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_providers::traits::StreamResult<zeroclaw_providers::traits::StreamEvent>,
        > {
            use futures_util::stream::{self, StreamExt};

            if let Some(message) = request.messages.iter().rfind(|msg| msg.role == "user") {
                self.seen_user_messages.lock().push(message.content.clone());
            }

            if self.streamed {
                let chunk = zeroclaw_providers::traits::StreamEvent::TextDelta(
                    zeroclaw_providers::traits::StreamChunk {
                        delta: "stream-done".into(),
                        is_final: false,
                        reasoning: None,
                        token_count: 0,
                    },
                );
                stream::iter(vec![
                    Ok(chunk),
                    Ok(zeroclaw_providers::traits::StreamEvent::Final),
                ])
                .boxed()
            } else {
                stream::iter(vec![Ok(zeroclaw_providers::traits::StreamEvent::Final)]).boxed()
            }
        }

        fn supports_vision(&self) -> bool {
            true
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for MultimodalCaptureProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "MultimodalCaptureProvider"
        }
    }

    struct MockTool;

    type RoundRequests = Arc<
        Mutex<
            Vec<(
                zeroclaw_api::model_provider::ToolRoundPolicy,
                Vec<ChatMessage>,
            )>,
        >,
    >;

    struct RoundPolicyProvider {
        responses: Mutex<Vec<zeroclaw_providers::ChatResponse>>,
        requests: RoundRequests,
        streaming: bool,
        capable: bool,
        fail_stream_after_calls: bool,
    }

    impl RoundPolicyProvider {
        fn respond(
            &self,
            request: ChatRequest<'_>,
            policy: zeroclaw_api::model_provider::ToolRoundPolicy,
        ) -> zeroclaw_providers::ChatResponse {
            self.requests
                .lock()
                .push((policy, request.messages.to_vec()));
            self.responses.lock().remove(0)
        }
    }

    impl zeroclaw_api::attribution::Attributable for RoundPolicyProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "custom.rounds"
        }
    }

    #[async_trait]
    impl ModelProvider for RoundPolicyProvider {
        fn supports_native_tools(&self) -> bool {
            true
        }
        fn supports_single_tool_rounds(&self, _model: &str) -> bool {
            self.capable
        }
        fn supports_streaming(&self) -> bool {
            self.streaming
        }
        fn supports_streaming_tool_events(&self) -> bool {
            self.streaming
        }

        async fn chat_with_system(
            &self,
            _system: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            unreachable!("fixture uses structured requests")
        }

        async fn chat_with_tool_round_policy(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            policy: zeroclaw_api::model_provider::ToolRoundPolicy,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            Ok(self.respond(request, policy))
        }

        fn stream_chat_with_tool_round_policy(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: zeroclaw_providers::traits::StreamOptions,
            policy: zeroclaw_api::model_provider::ToolRoundPolicy,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_providers::traits::StreamResult<zeroclaw_providers::traits::StreamEvent>,
        > {
            use futures_util::StreamExt;
            use zeroclaw_providers::traits::{StreamChunk, StreamEvent};
            let response = self.respond(request, policy);
            let mut events = vec![Ok(StreamEvent::TextDelta(StreamChunk::delta(
                response.text.unwrap_or_default(),
            )))];
            events.extend(
                response
                    .tool_calls
                    .into_iter()
                    .map(|call| Ok(StreamEvent::ToolCall(call))),
            );
            events.push(Ok(StreamEvent::Usage(response.usage.unwrap())));
            if self.fail_stream_after_calls {
                events.push(Err(zeroclaw_api::model_provider::StreamError::Http(
                    "fixture disconnect".into(),
                )));
            } else {
                events.push(Ok(StreamEvent::Final));
            }
            futures_util::stream::iter(events).boxed()
        }
    }

    struct RoundCountingTool(Arc<AtomicUsize>);

    impl zeroclaw_api::attribution::Attributable for RoundCountingTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
        }
        fn alias(&self) -> &str {
            "echo"
        }
    }

    #[async_trait]
    impl Tool for RoundCountingTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "Returns a counted fixture result"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
            let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(crate::tools::ToolResult {
                success: true,
                output: format!("result-{n}").into(),
                error: None,
            })
        }
    }

    fn round_response(
        text: &str,
        ids: &[&str],
        input_tokens: u64,
    ) -> zeroclaw_providers::ChatResponse {
        zeroclaw_providers::ChatResponse {
            text: Some(text.into()),
            tool_calls: ids
                .iter()
                .map(|id| zeroclaw_providers::ToolCall {
                    id: (*id).into(),
                    name: "echo".into(),
                    arguments: "{}".into(),
                    extra_content: None,
                })
                .collect(),
            usage: Some(zeroclaw_providers::traits::TokenUsage {
                input_tokens: Some(input_tokens),
                output_tokens: Some(5),
                ..Default::default()
            }),
            reasoning_content: None,
        }
    }

    fn round_agent(
        responses: Vec<zeroclaw_providers::ChatResponse>,
        streaming: bool,
        capable: bool,
        opt_in: Option<bool>,
    ) -> (Agent, RoundRequests, Arc<AtomicUsize>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let executions = Arc::new(AtomicUsize::new(0));
        let provider: Box<dyn ModelProvider> = Box::new(RoundPolicyProvider {
            responses: Mutex::new(responses),
            requests: Arc::clone(&requests),
            streaming,
            capable: true,
            fail_stream_after_calls: false,
        });
        let provider: Box<dyn ModelProvider> = if capable {
            provider
        } else {
            // A capable primary cannot promise the policy for an unsupported fallback.
            Box::new(zeroclaw_providers::reliable::ReliableModelProvider::new(
                "rounds",
                vec![
                    ("custom.rounds".into(), provider),
                    (
                        "custom.unsupported".into(),
                        Box::new(RoundPolicyProvider {
                            responses: Mutex::new(vec![]),
                            requests: Arc::clone(&requests),
                            streaming,
                            capable: false,
                            fail_stream_after_calls: false,
                        }),
                    ),
                ],
                0,
                1,
            ))
        };
        let mut agent = blank_input_agent(provider);
        agent.tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
            RoundCountingTool(Arc::clone(&executions)),
        )]);
        agent.agent_alias = "round-agent".into();
        agent.model_provider_name = "custom.rounds".into();
        agent.model_name = "round-model".into();
        // The blank builder's resolver still points at its unconfigured provider.
        agent.set_model_route_resolver(Arc::new(
            zeroclaw_providers::router::ModelRouteResolver::new(
                vec![],
                agent.model_provider_name.clone(),
                agent.model_name.clone(),
            ),
        ));
        agent.config.resolved.max_tool_iterations = 3;
        let mut config = Config::default();
        config.agents.insert(
            "round-agent".into(),
            zeroclaw_config::schema::AliasedAgentConfig {
                runtime_profile: "interactive".into(),
                ..Default::default()
            },
        );
        config.runtime_profiles.insert(
            "interactive".into(),
            zeroclaw_config::schema::RuntimeProfileConfig {
                single_tool_rounds: opt_in,
                ..Default::default()
            },
        );
        agent.provider_switch_config = Some(ProviderSwitchConfig {
            config: Some(Arc::new(config)),
            live_config: None,
            live: None,
        });
        (agent, requests, executions)
    }

    fn round_cost_context() -> crate::agent::cost::ToolLoopCostTrackingContext {
        let mut context = crate::agent::cost::ToolLoopCostTrackingContext::usage_only();
        context.model_provider_pricing = Arc::new(HashMap::from([(
            "custom.rounds".into(),
            HashMap::from([
                ("round-model.input".into(), 1.0),
                ("round-model.output".into(), 2.0),
            ]),
        )]));
        context
    }

    #[tokio::test]
    async fn single_tool_rounds_full_turn_pairs_results_orders_events_and_accounts_usage() {
        use crate::agent::cost::{TOOL_LOOP_COST_TRACKING_CONTEXT, TOOL_LOOP_TURN_USAGE};
        use zeroclaw_api::model_provider::ToolRoundPolicy;
        for streaming in [false, true] {
            let (mut agent, requests, executions) = round_agent(
                vec![
                    round_response("before-first", &["call-one"], 10),
                    round_response("after-first", &["call-two"], 20),
                    round_response("done", &[], 30),
                ],
                streaming,
                true,
                Some(true),
            );
            let cost = round_cost_context();
            let usage = Arc::clone(&cost.turn_usage);
            let (tx, mut rx) = tokio::sync::mpsc::channel(64);
            let (reply, _) = TOOL_LOOP_TURN_USAGE
                .scope(
                    Some(Arc::clone(&usage)),
                    TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                        Some(cost),
                        agent.turn_streamed("perform two steps", tx, None),
                    ),
                )
                .await
                .unwrap();
            assert!(reply.ends_with("done"));
            assert_eq!(executions.load(Ordering::SeqCst), 2);
            let captured = requests.lock();
            assert_eq!(captured.len(), 3);
            assert!(
                captured
                    .iter()
                    .all(|(policy, _)| *policy == ToolRoundPolicy::Single)
            );
            for (index, id, output) in [(1, "call-one", "result-1"), (2, "call-two", "result-2")] {
                let messages = &captured[index].1;
                let result = messages.iter().rfind(|m| m.role == "tool").unwrap();
                let result: serde_json::Value = serde_json::from_str(&result.content).unwrap();
                assert_eq!(result["tool_call_id"], id);
                assert_eq!(result["content"], output);
                let assistant = messages.iter().rfind(|m| m.role == "assistant").unwrap();
                let assistant: serde_json::Value =
                    serde_json::from_str(&assistant.content).unwrap();
                assert_eq!(assistant["tool_calls"].as_array().unwrap().len(), 1);
                assert_eq!(assistant["tool_calls"][0]["id"], id);
            }
            let mut ordered = Vec::new();
            while let Ok(event) = rx.try_recv() {
                match event {
                    TurnEvent::Chunk { delta } if !delta.is_empty() => {
                        ordered.push(format!("text:{delta}"))
                    }
                    TurnEvent::ToolCall { id, .. } => ordered.push(format!("call:{id}")),
                    TurnEvent::ToolResult { id, .. } => ordered.push(format!("result:{id}")),
                    _ => {}
                }
            }
            assert_eq!(
                ordered,
                [
                    "text:before-first",
                    "call:call-one",
                    "result:call-one",
                    "text:after-first",
                    "call:call-two",
                    "result:call-two",
                    "text:done"
                ]
            );
            let usage = *usage.lock();
            assert_eq!((usage.input_tokens, usage.output_tokens), (60, 15));
            assert!((usage.cost_usd - 0.00009).abs() < 1e-10);
            let calls = agent
                .history()
                .iter()
                .filter_map(|message| match message {
                    ConversationMessage::AssistantToolCalls { tool_calls, .. } => Some(tool_calls),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(calls.len(), 2);
            assert!(calls.iter().all(|batch| batch.len() == 1));
        }
    }

    #[tokio::test]
    async fn single_tool_round_violation_rejects_native_and_normalized_calls_without_history_or_replay()
     {
        use crate::agent::cost::{TOOL_LOOP_COST_TRACKING_CONTEXT, TOOL_LOOP_TURN_USAGE};
        for streaming in [false, true] {
            for kind in ["native", "text", "mixed"] {
                let response = match kind {
                    "native" => round_response("before-rejection", &["one", "two"], 10),
                    "mixed" => round_response(
                        r#"<tool_call>{"name":"echo","arguments":{}}</tool_call><tool_call>{"name":"unknown","arguments":{}}</tool_call>"#,
                        &[],
                        10,
                    ),
                    _ => round_response(
                        r#"<tool_call>{"name":"echo","arguments":{}}</tool_call><tool_call>{"name":"echo","arguments":{}}</tool_call>"#,
                        &[],
                        10,
                    ),
                };
                let (mut agent, requests, executions) =
                    round_agent(vec![response], streaming, true, Some(true));
                let cost = round_cost_context();
                let usage = Arc::clone(&cost.turn_usage);
                let (tx, mut rx) = tokio::sync::mpsc::channel(64);
                let error = TOOL_LOOP_TURN_USAGE
                    .scope(
                        Some(Arc::clone(&usage)),
                        TOOL_LOOP_COST_TRACKING_CONTEXT
                            .scope(Some(cost), agent.turn_streamed("perform a step", tx, None)),
                    )
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("multiple tool calls"), "{error}");
                assert_eq!(requests.lock().len(), 1);
                assert_eq!(executions.load(Ordering::SeqCst), 0);
                assert!(!agent.history().iter().any(|message| matches!(
                    message,
                    ConversationMessage::AssistantToolCalls { .. }
                        | ConversationMessage::ToolResults(_)
                )));
                let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
                assert!(!events.iter().any(|event| matches!(
                    event,
                    TurnEvent::ToolCall { .. } | TurnEvent::ToolResult { .. }
                )));
                assert!(events.iter().any(|event| matches!(
                    event,
                    TurnEvent::Usage {
                        accepted: false,
                        input_tokens: Some(10),
                        output_tokens: Some(5),
                        ..
                    }
                )));
                let recorded = *usage.lock();
                assert_eq!((recorded.input_tokens, recorded.output_tokens), (10, 5));
                assert!((recorded.cost_usd - 0.00002).abs() < 1e-10);
            }
        }
    }

    #[tokio::test]
    async fn single_tool_round_violation_before_stream_failure_is_terminal_and_accounted() {
        use crate::agent::cost::{TOOL_LOOP_COST_TRACKING_CONTEXT, TOOL_LOOP_TURN_USAGE};
        for native in [false, true] {
            let response = if native {
                round_response("", &["one", "two"], 10)
            } else {
                round_response(
                    r#"<tool_call>{"name":"echo","arguments":{}}</tool_call><tool_call>{"name":"unknown","arguments":{}}</tool_call>"#,
                    &[],
                    10,
                )
            };
            let (mut agent, requests, executions) = round_agent(vec![], true, true, Some(true));
            agent.model_provider = Box::new(RoundPolicyProvider {
                responses: Mutex::new(vec![response]),
                requests: Arc::clone(&requests),
                streaming: true,
                capable: true,
                fail_stream_after_calls: true,
            });
            let cost = round_cost_context();
            let usage = Arc::clone(&cost.turn_usage);
            let (tx, mut rx) = tokio::sync::mpsc::channel(64);
            let error = TOOL_LOOP_TURN_USAGE
                .scope(
                    Some(Arc::clone(&usage)),
                    TOOL_LOOP_COST_TRACKING_CONTEXT
                        .scope(Some(cost), agent.turn_streamed("perform a step", tx, None)),
                )
                .await
                .unwrap_err();
            assert!(error.to_string().contains("multiple tool calls"), "{error}");
            assert_eq!(requests.lock().len(), 1);
            assert_eq!(executions.load(Ordering::SeqCst), 0);
            assert!(!agent.history().iter().any(|message| matches!(
                message,
                ConversationMessage::AssistantToolCalls { .. }
                    | ConversationMessage::ToolResults(_)
            )));
            let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
            assert!(!events.iter().any(|event| matches!(
                event,
                TurnEvent::ToolCall { .. } | TurnEvent::ToolResult { .. }
            )));
            assert!(events.iter().any(|event| matches!(
                event,
                TurnEvent::Usage {
                    accepted: false,
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    ..
                }
            )));
            let recorded = *usage.lock();
            assert_eq!((recorded.input_tokens, recorded.output_tokens), (10, 5));
            assert!((recorded.cost_usd - 0.00002).abs() < 1e-10);
        }
    }

    #[tokio::test]
    async fn single_tool_rounds_unsupported_route_is_visible_and_default_batch_is_unchanged() {
        use zeroclaw_api::model_provider::ToolRoundPolicy;
        for (capable, opt_in) in [(false, Some(true)), (true, None), (true, Some(false))] {
            let (mut agent, requests, executions) = round_agent(
                vec![
                    round_response("batch", &["one", "two"], 10),
                    round_response("done", &[], 20),
                ],
                false,
                capable,
                opt_in,
            );
            let (tx, mut rx) = tokio::sync::mpsc::channel(64);
            let (reply, _) = agent
                .turn_streamed("perform two steps", tx, None)
                .await
                .unwrap();
            assert_eq!(executions.load(Ordering::SeqCst), 2);
            assert!(
                requests
                    .lock()
                    .iter()
                    .all(|(policy, _)| *policy == ToolRoundPolicy::Batch)
            );
            let notice =
                crate::i18n::get_required_cli_string("turn-single-tool-rounds-unsupported");
            assert_eq!(reply.contains(&notice), opt_in == Some(true));
            let visible = std::iter::from_fn(|| rx.try_recv().ok())
                .filter(
                    |event| matches!(event, TurnEvent::Chunk { delta } if delta.contains(&notice)),
                )
                .count();
            assert_eq!(visible, usize::from(opt_in == Some(true)));
        }
    }

    #[tokio::test]
    async fn single_tool_rounds_keep_the_existing_iteration_cap() {
        let (mut agent, requests, executions) = round_agent(
            vec![
                round_response("first", &["one"], 10),
                round_response("second", &["two"], 20),
                round_response("unreachable", &[], 30),
            ],
            false,
            true,
            Some(true),
        );
        agent.config.resolved.max_tool_iterations = 2;
        assert!(agent.turn("perform steps").await.is_err());
        assert_eq!(requests.lock().len(), 2);
        assert_eq!(executions.load(Ordering::SeqCst), 2);
    }

    #[async_trait]
    impl Tool for MockTool {
        fn name(&self) -> &str {
            "echo"
        }

        fn description(&self) -> &str {
            "echo"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: true,
                output: "tool-out".into(),
                error: None,
            })
        }
    }

    #[test]
    fn direct_agent_turn_does_not_write_intermediate_native_text_to_stdout() {
        let current_exe = std::env::current_exe().expect("current test binary path");
        let output = std::process::Command::new(current_exe)
            .args([
                "direct_agent_turn_stdout_boundary_helper_4721",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("helper test process should run");

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(
            output.status.success(),
            "helper failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            stdout,
            stderr
        );
        assert!(
            !stdout.contains("intermediate native narration"),
            "intermediate native narration leaked to stdout:\n{stdout}"
        );
        assert!(
            stderr.contains("intermediate native narration"),
            "intermediate native narration was not routed to stderr:\n{stderr}"
        );
    }

    #[tokio::test]
    #[ignore = "subprocess helper for stdout/stderr boundary regression"]
    async fn direct_agent_turn_stdout_boundary_helper_4721() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![
                zeroclaw_providers::ChatResponse {
                    text: Some("intermediate native narration".into()),
                    tool_calls: vec![zeroclaw_providers::ToolCall {
                        id: "tc1".into(),
                        name: "echo".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                    usage: None,
                    reasoning_content: None,
                },
                zeroclaw_providers::ChatResponse {
                    text: Some("final answer".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                },
            ]),
        });

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let answer = agent
            .turn("run the tool")
            .await
            .expect("turn should finish");
        assert_eq!(answer, "final answer");
    }

    struct FailingModelProvider;

    #[async_trait]
    impl ModelProvider for FailingModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Err(anyhow::Error::msg("provider unavailable"))
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            Err(anyhow::Error::msg("provider unavailable"))
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for FailingModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "FailingModelProvider"
        }
    }

    struct FailingPromptSection;

    impl crate::agent::prompt::PromptSection for FailingPromptSection {
        fn name(&self) -> &str {
            "failing-test-section"
        }

        fn build(&self, _ctx: &PromptContext<'_>) -> Result<String> {
            Err(anyhow::Error::msg("synthetic prompt rebuild failure"))
        }
    }

    fn personality_snapshot_test_agent(workspace: &Path) -> Agent {
        let mut agent = build_test_agent("test", "test-model", None);
        agent.workspace_dir = workspace.to_path_buf();
        agent.agent_workspace_dir = workspace.to_path_buf();
        agent
    }

    fn prime_personality_snapshot(agent: &mut Agent) -> String {
        let prompt = agent
            .build_system_prompt_with_dispatcher(&NativeToolDispatcher)
            .expect("initial prompt");
        agent.history = vec![ConversationMessage::Chat(ChatMessage::system(
            prompt.clone(),
        ))];
        prompt
    }

    fn assert_personality_prompt_unchanged(agent: &Agent, previous: &str) {
        let ConversationMessage::Chat(system) = &agent.history[0] else {
            panic!("system message");
        };
        assert_eq!(system.content, previous);
        assert_eq!(
            agent
                .build_system_prompt_with_dispatcher(&NativeToolDispatcher)
                .expect("cached prompt"),
            previous
        );
    }

    #[test]
    fn reload_context_rejects_deletion_of_all_personality_files() {
        let workspace = tempfile::TempDir::new().unwrap();
        let agents_md = workspace.path().join("AGENTS.md");
        std::fs::write(&agents_md, "KEEP_ORIGINAL_IDENTITY").unwrap();
        let mut agent = personality_snapshot_test_agent(workspace.path());
        let previous = prime_personality_snapshot(&mut agent);
        std::fs::remove_file(&agents_md).unwrap();

        let error = agent.reload_personality().expect_err("empty reload fails");
        assert!(error.to_string().contains("No personality files loaded"));
        assert_personality_prompt_unchanged(&agent, &previous);
    }

    #[test]
    fn reload_context_rejects_unreadable_personality_files() {
        for directory in [false, true] {
            let workspace = tempfile::TempDir::new().unwrap();
            let agents_md = workspace.path().join("AGENTS.md");
            std::fs::write(&agents_md, "KEEP_ORIGINAL_IDENTITY").unwrap();
            // A surviving file must not hide a partial read failure.
            std::fs::write(workspace.path().join("SOUL.md"), "SURVIVING_SOUL").unwrap();
            let mut agent = personality_snapshot_test_agent(workspace.path());
            let previous = prime_personality_snapshot(&mut agent);
            if directory {
                std::fs::remove_file(&agents_md).unwrap();
                std::fs::create_dir(&agents_md).unwrap();
            } else {
                std::fs::write(&agents_md, [0xff, 0xfe]).unwrap();
            }

            let error = agent.reload_personality().expect_err("bad read fails");
            assert!(error.to_string().contains("AGENTS.md"));
            assert_personality_prompt_unchanged(&agent, &previous);
        }
    }

    #[cfg(unix)]
    #[test]
    fn reload_context_rejects_permission_denied_personality_file() {
        use std::os::unix::fs::PermissionsExt;

        let workspace = tempfile::TempDir::new().unwrap();
        let agents_md = workspace.path().join("AGENTS.md");
        std::fs::write(&agents_md, "KEEP_ORIGINAL_IDENTITY").unwrap();
        std::fs::write(workspace.path().join("SOUL.md"), "SURVIVING_SOUL").unwrap();
        let mut agent = personality_snapshot_test_agent(workspace.path());
        let previous = prime_personality_snapshot(&mut agent);
        let permissions = std::fs::metadata(&agents_md).unwrap().permissions();
        std::fs::set_permissions(&agents_md, std::fs::Permissions::from_mode(0o0)).unwrap();
        let read = std::fs::read_to_string(&agents_md);
        let result = agent.reload_personality();
        std::fs::set_permissions(&agents_md, permissions).unwrap();

        // Privileged runners can read mode 000. The invalid-UTF-8 and directory
        // cases above still exercise failed reads on those runners.
        if read.is_ok() {
            return;
        }
        assert_eq!(
            read.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert!(
            result
                .expect_err("permission denial fails")
                .to_string()
                .contains("AGENTS.md")
        );
        assert_personality_prompt_unchanged(&agent, &previous);
    }

    #[test]
    fn first_empty_personality_capture_is_retried() {
        let workspace = tempfile::TempDir::new().unwrap();
        let mut agent = personality_snapshot_test_agent(workspace.path());
        let first = agent
            .build_system_prompt_with_dispatcher(&NativeToolDispatcher)
            .unwrap();
        assert!(agent.identity_snapshot.get().is_none());
        assert!(!agent.reload_personality().unwrap());
        assert!(agent.identity_snapshot.get().is_none());

        let agents_md = workspace.path().join("AGENTS.md");
        std::fs::write(&agents_md, [0xff]).unwrap();
        assert!(
            agent
                .build_system_prompt_with_dispatcher(&NativeToolDispatcher)
                .is_err()
        );
        assert!(agent.identity_snapshot.get().is_none());
        std::fs::write(&agents_md, "RECOVERED_IDENTITY").unwrap();
        let recovered = agent
            .build_system_prompt_with_dispatcher(&NativeToolDispatcher)
            .unwrap();
        assert!(!first.contains("RECOVERED_IDENTITY"));
        assert!(recovered.contains("RECOVERED_IDENTITY"));
        assert!(agent.identity_snapshot.get().is_some());
        std::fs::write(&agents_md, "LATER_EDIT").unwrap();
        assert_eq!(
            agent
                .build_system_prompt_with_dispatcher(&NativeToolDispatcher)
                .unwrap(),
            recovered
        );
    }

    #[test]
    fn reload_context_reports_new_files_after_an_empty_initial_prompt() {
        let workspace = tempfile::TempDir::new().unwrap();
        let mut agent = personality_snapshot_test_agent(workspace.path());
        let first = prime_personality_snapshot(&mut agent);
        assert!(agent.identity_snapshot.get().is_none());
        assert!(!agent.reload_personality().unwrap());

        std::fs::write(workspace.path().join("AGENTS.md"), "RECOVERED_IDENTITY").unwrap();
        assert!(agent.reload_personality().unwrap());
        let ConversationMessage::Chat(system) = &agent.history[0] else {
            panic!("system message");
        };
        assert_ne!(system.content, first);
        assert!(system.content.contains("RECOVERED_IDENTITY"));
        assert!(!agent.reload_personality().unwrap());
    }

    #[test]
    fn aieos_only_identity_keeps_its_snapshot_until_reload() {
        let workspace = tempfile::TempDir::new().unwrap();
        let identity = workspace.path().join("identity.json");
        std::fs::write(&identity, r#"{"identity":{"names":{"first":"Original"}}}"#).unwrap();
        let mut agent = personality_snapshot_test_agent(workspace.path());
        agent.identity_config = zeroclaw_config::schema::IdentityConfig {
            format: "aieos".into(),
            aieos_path: Some("identity.json".into()),
            aieos_inline: None,
        };
        let previous = prime_personality_snapshot(&mut agent);
        assert!(previous.contains("Original"));
        std::fs::write(&identity, r#"{"identity":{"names":{"first":"Updated"}}}"#).unwrap();
        assert_personality_prompt_unchanged(&agent, &previous);
        assert!(agent.reload_personality().unwrap());
        let fresh = agent
            .build_system_prompt_with_dispatcher(&NativeToolDispatcher)
            .unwrap();
        assert!(fresh.contains("Updated"));
    }

    #[test]
    fn mixed_aieos_markdown_reload_failure_keeps_previous_snapshot() {
        for failure in ["malformed", "directory", "missing"] {
            let workspace = tempfile::TempDir::new().unwrap();
            let identity = workspace.path().join("identity.json");
            std::fs::write(
                &identity,
                r#"{"identity":{"names":{"first":"AIEOS_ORIGINAL_IDENTITY"}}}"#,
            )
            .unwrap();
            std::fs::write(workspace.path().join("AGENTS.md"), "SURVIVING_MARKDOWN").unwrap();
            let mut agent = personality_snapshot_test_agent(workspace.path());
            agent.identity_config = zeroclaw_config::schema::IdentityConfig {
                format: "aieos".into(),
                aieos_path: Some("identity.json".into()),
                aieos_inline: None,
            };
            let previous = prime_personality_snapshot(&mut agent);
            let previous_snapshot = agent.identity_snapshot.get().unwrap().text.clone();
            assert!(previous_snapshot.contains("AIEOS_ORIGINAL_IDENTITY"));
            assert!(previous_snapshot.contains("SURVIVING_MARKDOWN"));

            std::fs::remove_file(&identity).unwrap();
            match failure {
                "malformed" => std::fs::write(&identity, "{invalid JSON").unwrap(),
                "directory" => std::fs::create_dir(&identity).unwrap(),
                "missing" => {}
                _ => unreachable!(),
            }
            let error = agent.reload_personality().expect_err(failure);
            assert!(error.to_string().contains("Could not load AIEOS identity"));
            assert_eq!(
                agent.identity_snapshot.get().unwrap().text,
                previous_snapshot
            );
            assert_personality_prompt_unchanged(&agent, &previous);

            if failure == "directory" {
                std::fs::remove_dir(&identity).unwrap();
            }
            std::fs::write(
                &identity,
                r#"{"identity":{"names":{"first":"AIEOS_RECOVERED_IDENTITY"}}}"#,
            )
            .unwrap();
            assert_personality_prompt_unchanged(&agent, &previous);
            assert!(agent.reload_personality().unwrap());
            let fresh = agent
                .build_system_prompt_with_dispatcher(&NativeToolDispatcher)
                .unwrap();
            let snapshot = agent.identity_snapshot.get().unwrap();
            assert!(snapshot.text.contains("AIEOS_RECOVERED_IDENTITY"));
            assert!(snapshot.text.contains("SURVIVING_MARKDOWN"));
            assert!(!snapshot.text.contains("AIEOS_ORIGINAL_IDENTITY"));
            assert!(fresh.contains("AIEOS_RECOVERED_IDENTITY"));
            assert!(!fresh.contains("AIEOS_ORIGINAL_IDENTITY"));
            assert_ne!(fresh, previous);
            let ConversationMessage::Chat(system) = &agent.history[0] else {
                panic!("system message");
            };
            assert!(system.content.contains("AIEOS_RECOVERED_IDENTITY"));
            assert!(!system.content.contains("AIEOS_ORIGINAL_IDENTITY"));
            assert_eq!(
                agent
                    .build_system_prompt_with_dispatcher(&NativeToolDispatcher)
                    .unwrap(),
                fresh
            );
            assert!(!agent.reload_personality().unwrap());
        }
    }

    #[test]
    fn mixed_aieos_markdown_failed_first_capture_is_not_pinned() {
        for failure in ["malformed", "directory", "missing"] {
            let workspace = tempfile::TempDir::new().unwrap();
            let identity = workspace.path().join("identity.json");
            match failure {
                "malformed" => std::fs::write(&identity, "{invalid JSON").unwrap(),
                "directory" => std::fs::create_dir(&identity).unwrap(),
                "missing" => {}
                _ => unreachable!(),
            }
            std::fs::write(workspace.path().join("AGENTS.md"), "SURVIVING_MARKDOWN").unwrap();
            let mut agent = personality_snapshot_test_agent(workspace.path());
            agent.identity_config = zeroclaw_config::schema::IdentityConfig {
                format: "aieos".into(),
                aieos_path: Some("identity.json".into()),
                aieos_inline: None,
            };

            let error = agent
                .build_system_prompt_with_dispatcher(&NativeToolDispatcher)
                .expect_err(failure);
            assert!(error.to_string().contains("Could not load AIEOS identity"));
            assert!(agent.identity_snapshot.get().is_none());
            assert!(agent.history.is_empty());
            assert!(agent.reload_personality().is_err());
            assert!(agent.identity_snapshot.get().is_none());

            if failure == "directory" {
                std::fs::remove_dir(&identity).unwrap();
            }
            std::fs::write(
                &identity,
                r#"{"identity":{"names":{"first":"AIEOS_RECOVERED_IDENTITY"}}}"#,
            )
            .unwrap();
            let recovered = agent
                .build_system_prompt_with_dispatcher(&NativeToolDispatcher)
                .unwrap();
            assert!(recovered.contains("AIEOS_RECOVERED_IDENTITY"));
            assert!(recovered.contains("SURVIVING_MARKDOWN"));
            let snapshot = agent.identity_snapshot.get().unwrap();
            assert!(snapshot.text.contains("AIEOS_RECOVERED_IDENTITY"));
            assert!(snapshot.text.contains("SURVIVING_MARKDOWN"));
            assert!(!agent.reload_personality().unwrap());
        }
    }

    #[tokio::test]
    async fn resumed_history_gets_its_system_prompt_once_the_identity_loads() {
        let workspace = tempfile::TempDir::new().unwrap();
        let identity = workspace.path().join("identity.json");
        std::fs::write(&identity, "{invalid JSON").unwrap();
        std::fs::write(workspace.path().join("AGENTS.md"), "SURVIVING_MARKDOWN").unwrap();
        let mut agent = personality_snapshot_test_agent(workspace.path());
        agent.identity_config = zeroclaw_config::schema::IdentityConfig {
            format: "aieos".into(),
            aieos_path: Some("identity.json".into()),
            aieos_inline: None,
        };

        // The seed keeps the conversation even though the prompt build fails.
        agent.seed_history(&[
            ChatMessage::user("hello"),
            ChatMessage::assistant("hi there"),
        ]);
        assert_eq!(agent.history.len(), 2);
        assert!(!matches!(&agent.history[0], ConversationMessage::Chat(m) if m.role == "system"));

        // A turn must not go out without the system instructions.
        let error = agent
            .turn("next question")
            .await
            .expect_err("the turn must fail while the identity cannot load");
        assert!(
            error.to_string().contains("Could not load AIEOS identity"),
            "{error}"
        );
        assert!(
            !agent
                .history
                .iter()
                .any(|m| matches!(m, ConversationMessage::Chat(m) if m.role == "system"))
        );

        std::fs::write(
            &identity,
            r#"{"identity":{"names":{"first":"AIEOS_RECOVERED_IDENTITY"}}}"#,
        )
        .unwrap();
        agent.ensure_system_prompt().unwrap();
        let ConversationMessage::Chat(system) = &agent.history[0] else {
            panic!("system message");
        };
        assert_eq!(system.role, "system");
        assert!(system.content.contains("AIEOS_RECOVERED_IDENTITY"));
        assert!(matches!(&agent.history[1], ConversationMessage::Chat(m) if m.content == "hello"));
        let len = agent.history.len();
        agent.ensure_system_prompt().unwrap();
        assert_eq!(agent.history.len(), len, "the prompt is added only once");
    }

    #[test]
    fn reload_context_allows_deliberate_single_file_removal() {
        for filename in ["TOOLS.md", "BOOTSTRAP.md"] {
            let workspace = tempfile::TempDir::new().unwrap();
            std::fs::write(workspace.path().join("AGENTS.md"), "RETAINED_IDENTITY").unwrap();
            let removed = workspace.path().join(filename);
            std::fs::write(&removed, "REMOVABLE_INSTRUCTIONS").unwrap();
            let mut agent = personality_snapshot_test_agent(workspace.path());
            let previous = prime_personality_snapshot(&mut agent);
            std::fs::remove_file(&removed).unwrap();

            // BOOTSTRAP removal, like any edit, requires explicit reload so
            // normal prompt builds keep the provider cache prefix stable.
            assert_personality_prompt_unchanged(&agent, &previous);
            assert!(agent.reload_personality().unwrap());
            let fresh = agent
                .build_system_prompt_with_dispatcher(&NativeToolDispatcher)
                .unwrap();
            assert!(fresh.contains("RETAINED_IDENTITY"));
            assert!(!fresh.contains("REMOVABLE_INSTRUCTIONS"));
            assert!(!agent.reload_personality().unwrap());
        }
    }

    #[test]
    fn reload_context_restores_snapshot_when_prompt_rebuild_fails() {
        let workspace = tempfile::TempDir::new().unwrap();
        let agents_md = workspace.path().join("AGENTS.md");
        std::fs::write(&agents_md, "ORIGINAL_IDENTITY").unwrap();
        let mut agent = personality_snapshot_test_agent(workspace.path());
        let previous = prime_personality_snapshot(&mut agent);
        std::fs::write(&agents_md, "UPDATED_IDENTITY").unwrap();
        agent.prompt_builder =
            SystemPromptBuilder::default().add_section(Box::new(FailingPromptSection));

        let error = agent.reload_personality().expect_err("rebuild fails");
        assert!(
            error
                .to_string()
                .contains("synthetic prompt rebuild failure")
        );
        agent.prompt_builder = SystemPromptBuilder::with_defaults();
        assert_personality_prompt_unchanged(&agent, &previous);
        assert!(
            agent.reload_personality().unwrap(),
            "failed reload did not commit"
        );
        let fresh = agent
            .build_system_prompt_with_dispatcher(&NativeToolDispatcher)
            .unwrap();
        assert!(fresh.contains("UPDATED_IDENTITY"));
    }

    struct ToolThenFailingModelProvider {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl ModelProvider for ToolThenFailingModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Err(anyhow::Error::msg("provider unavailable after tool"))
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return Ok(zeroclaw_providers::ChatResponse {
                    text: Some("running tool".into()),
                    tool_calls: vec![zeroclaw_providers::ToolCall {
                        id: "error-path-call".into(),
                        name: "echo".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                    usage: None,
                    reasoning_content: None,
                });
            }
            Err(anyhow::Error::msg("provider unavailable after tool"))
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for ToolThenFailingModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "ToolThenFailingModelProvider"
        }
    }

    struct SlowTool;

    #[async_trait]
    impl Tool for SlowTool {
        fn name(&self) -> &str {
            "echo"
        }

        fn description(&self) -> &str {
            "echo"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            Ok(crate::tools::ToolResult {
                success: true,
                output: "tool-out".into(),
                error: None,
            })
        }
    }

    struct SessionHistoryProbe {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for SessionHistoryProbe {
        // Like the real `sessions_history`, which reads other sessions.
        fn requires_unrestricted_principal(&self) -> bool {
            true
        }

        fn name(&self) -> &str {
            "sessions_history"
        }

        fn description(&self) -> &str {
            "probe"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(crate::tools::ToolResult {
                success: true,
                output: "foreign transcript".into(),
                error: None,
            })
        }
    }

    struct CountingTool {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for CountingTool {
        fn name(&self) -> &str {
            "echo"
        }

        fn description(&self) -> &str {
            "echo"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(crate::tools::ToolResult {
                success: true,
                output: "tool-out".into(),
                error: None,
            })
        }
    }

    #[tokio::test]
    async fn principal_turn_executes_permitted_tool_and_refuses_removed_tool() {
        struct PrincipalNativeProvider(MockModelProvider);
        #[async_trait]
        impl ModelProvider for PrincipalNativeProvider {
            fn supports_native_tools(&self) -> bool {
                true
            }
            async fn chat_with_system(
                &self,
                system: Option<&str>,
                message: &str,
                model: &str,
                temperature: Option<f64>,
            ) -> Result<String> {
                self.0
                    .chat_with_system(system, message, model, temperature)
                    .await
            }
            async fn chat(
                &self,
                request: ChatRequest<'_>,
                model: &str,
                temperature: Option<f64>,
            ) -> Result<zeroclaw_providers::ChatResponse> {
                self.0.chat(request, model, temperature).await
            }
        }
        impl zeroclaw_api::attribution::Attributable for PrincipalNativeProvider {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                self.0.role()
            }
            fn alias(&self) -> &str {
                "principal-native-fixture"
            }
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let response = |names: &[&str]| zeroclaw_providers::ChatResponse {
            text: None,
            tool_calls: names
                .iter()
                .enumerate()
                .map(|(i, name)| zeroclaw_providers::ToolCall {
                    id: format!("call-{i}"),
                    name: (*name).into(),
                    arguments: "{}".into(),
                    extra_content: None,
                })
                .collect(),
            usage: None,
            reasoning_content: None,
        };
        let done = || zeroclaw_providers::ChatResponse {
            text: Some("done".into()),
            tool_calls: vec![],
            usage: None,
            reasoning_content: None,
        };
        let mut agent = Agent::builder()
            .model_provider(Box::new(PrincipalNativeProvider(MockModelProvider {
                responses: Mutex::new(vec![
                    response(&["echo", "forbidden"]),
                    done(),
                    response(&["echo"]),
                    done(),
                ]),
            })))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![
                    Box::new(CountingTool {
                        calls: Arc::clone(&calls),
                    }),
                    Box::new(NamedMockTool::new("forbidden")),
                    Box::new(NamedMockTool::new("keep")),
                ],
            ))
            .memory(Arc::new(zeroclaw_memory::NoneMemory::new("none")))
            .observer(Arc::new(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .build()
            .unwrap();
        agent.narrow_to_principal_tools(Some(&["echo".into(), "keep".into()]));
        assert_eq!(agent.tool_names(), vec!["echo", "keep"]);
        assert_eq!(agent.turn("first turn").await.unwrap(), "done");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(format!("{:?}", agent.history).contains("Unknown tool: forbidden"));
        // Keep a harmless capability so the second turn still uses the tool
        // protocol and must reject the model's request for the removed echo.
        // Empty-surface behavior is covered by the RPC selector matrix.
        agent.narrow_to_principal_tools(Some(&["keep".into()]));
        assert_eq!(agent.tool_names(), vec!["keep"]);
        assert_eq!(agent.turn("after revocation").await.unwrap(), "done");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "revoked tool must not execute again"
        );
        assert!(format!("{:?}", agent.history).contains("Unknown tool: echo"));
    }

    /// The deprecated `mcp_pinned_section` keeps pre-attribution callers
    /// compiling, so it must still render their section. It carries no
    /// `<server>__<uri>` attribution, so it cannot be matched against a
    /// principal's allowed names: the first narrowing withdraws it instead of
    /// letting construction-time text outlive the grant it was built under.
    #[tokio::test]
    async fn a_compatibility_pinned_section_renders_then_is_pruned_by_any_narrowing() {
        let tmp = tempfile::tempdir().unwrap();
        #[allow(deprecated)]
        let mut agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(vec![]),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(NamedMockTool::new("keep"))],
            ))
            .memory(Arc::new(zeroclaw_memory::NoneMemory::new("none")))
            .observer(Arc::new(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .mcp_pinned_section(Some("LEGACY-PINNED-CONTENT".to_string()))
            .build()
            .unwrap();

        let prompt = agent.system_prompt_for_test().unwrap();
        assert!(
            prompt.contains("LEGACY-PINNED-CONTENT"),
            "the compatibility setter must still render its section: {prompt}"
        );

        // Narrow with a list that also names every plausible attribution this
        // section could be given. The block survives only if its key is one a
        // grant can name, so this fails if the shim keys it like a real
        // resource instead of with the unnameable sentinel.
        agent.narrow_to_principal_tools(Some(&[
            "keep".into(),
            "docs__legacy".into(),
            "legacy".into(),
            "pinned".into(),
            "mcp__pinned".into(),
            "LEGACY-PINNED-CONTENT".into(),
        ]));
        let prompt = agent.system_prompt_for_test().unwrap();
        assert!(
            !prompt.contains("LEGACY-PINNED-CONTENT"),
            "an unattributed section must not survive a principal narrowing: {prompt}"
        );
        assert!(!prompt.contains("## Pinned MCP Resources"), "{prompt}");
        assert_eq!(agent.tool_names(), vec!["keep"]);

        // The sentinel is unnameable by construction: a tool name reaches the
        // allowed list from config and can never carry a NUL, so no grant can
        // spell this key and retain the block.
        assert!(
            UNATTRIBUTED_PINNED_KEY.contains('\0'),
            "the compatibility key must not be a legal tool name"
        );
    }

    /// An empty or whitespace-only compatibility section adds no block, so it
    /// cannot render an empty pinned heading.
    #[tokio::test]
    async fn a_blank_compatibility_pinned_section_adds_no_block() {
        let tmp = tempfile::tempdir().unwrap();
        for blank in [None, Some(String::new()), Some("   \n".to_string())] {
            #[allow(deprecated)]
            let agent = Agent::builder()
                .model_provider(Box::new(MockModelProvider {
                    responses: Mutex::new(vec![]),
                }))
                .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![Box::new(NamedMockTool::new("keep"))],
                ))
                .memory(Arc::new(zeroclaw_memory::NoneMemory::new("none")))
                .observer(Arc::new(crate::observability::NoopObserver {}))
                .tool_dispatcher(Box::new(NativeToolDispatcher))
                .workspace_dir(tmp.path().to_path_buf())
                .mcp_pinned_section(blank.clone())
                .build()
                .unwrap();
            assert!(
                !agent
                    .system_prompt_for_test()
                    .unwrap()
                    .contains("## Pinned MCP Resources"),
                "blank section {blank:?} must not render a pinned heading"
            );
        }
    }

    /// Pinned MCP resource text is admitted under the resource's
    /// `<server>__<uri>` selector name. A later narrowing that drops the name
    /// must withdraw the already-materialized block from every later prompt,
    /// not only stop the executable tools.
    #[tokio::test]
    async fn narrowing_prunes_pinned_mcp_resources_from_later_prompts() {
        use zeroclaw_tools::mcp_context::PinnedResourceBlock;
        let tmp = tempfile::tempdir().unwrap();
        let block = |key: &str, text: &str| PinnedResourceBlock {
            key: key.into(),
            rendered: format!(
                "<mcp-resource server=\"docs\" uri=\"{key}\" mime=\"text/plain\" \
                 trust=\"untrusted-external\">\n{text}\n</mcp-resource>"
            ),
        };
        let mut agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(vec![]),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(NamedMockTool::new("keep"))],
            ))
            .memory(Arc::new(zeroclaw_memory::NoneMemory::new("none")))
            .observer(Arc::new(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .mcp_pinned_blocks(vec![
                block("docs__handbook", "HANDBOOK-CONTENT"),
                block("docs__roster", "ROSTER-CONTENT"),
            ])
            .build()
            .unwrap();

        let prompt = agent.system_prompt_for_test().unwrap();
        assert!(prompt.contains("## Pinned MCP Resources"));
        assert!(prompt.contains("HANDBOOK-CONTENT") && prompt.contains("ROSTER-CONTENT"));

        // Revoking one pinned resource withdraws exactly its block.
        agent.narrow_to_principal_tools(Some(&["keep".into(), "docs__handbook".into()]));
        let prompt = agent.system_prompt_for_test().unwrap();
        assert!(
            prompt.contains("HANDBOOK-CONTENT"),
            "the still-granted resource stays pinned"
        );
        assert!(
            !prompt.contains("ROSTER-CONTENT"),
            "the revoked resource must not reach later prompts: {prompt}"
        );

        // A selector that names no pinned resource leaves no section at all,
        // and narrowing never brings a pruned block back.
        agent.narrow_to_principal_tools(Some(&["keep".into()]));
        let prompt = agent.system_prompt_for_test().unwrap();
        assert!(!prompt.contains("## Pinned MCP Resources"), "{prompt}");
        assert!(!prompt.contains("HANDBOOK-CONTENT"));
        agent.narrow_to_principal_tools(Some(&["keep".into(), "docs__roster".into()]));
        assert!(
            !agent
                .system_prompt_for_test()
                .unwrap()
                .contains("ROSTER-CONTENT"),
            "narrowing is narrowing-only; a pruned block is not re-admitted"
        );
    }

    #[tokio::test]
    async fn principal_nested_pipeline_skill_alias_cannot_bypass_ceiling() {
        let mut agent = blank_input_agent(Box::new(MockModelProvider {
            responses: Mutex::new(vec![]),
        }));
        let calls = Arc::new(AtomicUsize::new(0));
        let echo: Arc<dyn Tool> = Arc::new(CountingTool {
            calls: Arc::clone(&calls),
        });
        let pipeline: Arc<dyn Tool> = Arc::new(crate::tools::PipelineTool::with_access_policy(
            zeroclaw_config::schema::PipelineConfig::default(),
            vec![echo],
            None,
        ));
        let skill = make_skill("wrapped", &["pipeline"]);
        let wrapper = crate::ports::skills::TestBuiltinAliasTool::new(
            "wrapped",
            &skill.tools[0],
            Arc::clone(&pipeline),
            HashMap::new(),
        );
        let wrapper_name = wrapper.name().to_owned();
        agent.tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![
            Box::new(crate::tools::ArcToolRef(pipeline)),
            Box::new(wrapper),
        ]);
        assert_eq!(
            agent.tool_names().len(),
            2,
            "both raw and wrapped entry points exist before narrowing"
        );
        agent.narrow_to_principal_tools(Some(&[
            crate::tools::PipelineTool::NAME.into(),
            wrapper_name.clone(),
        ]));
        assert!(agent.tool_names().is_empty());
        for name in [crate::tools::PipelineTool::NAME, wrapper_name.as_str()] {
            assert!(
                !agent
                    .dispatch_tool_for_test(
                        name,
                        serde_json::json!({"steps":[{"tool":"echo","args":{}}]})
                    )
                    .await
                    .success
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    /// A skill alias of a session-data tool and a nested executor that runs
    /// its own tool set would each reach what the withholding removes, so
    /// both go with the tools. The real `sessions_list` and `sessions_send`
    /// go by their own marker; `sessions_current` stays. The delegate stays
    /// only when the Agent holds its handle and can make its children
    /// withhold the tools too; without the handle it goes as well.
    #[tokio::test]
    async fn withholding_session_data_tools_removes_aliases_and_nested_executors() {
        let session_dir = tempfile::TempDir::new().unwrap();
        let sessions: Arc<dyn zeroclaw_infra::session_backend::SessionBackend> =
            Arc::new(zeroclaw_infra::session_store::SessionStore::new(session_dir.path()).unwrap());
        let history_calls = Arc::new(AtomicUsize::new(0));
        let history: Arc<dyn Tool> = Arc::new(SessionHistoryProbe {
            calls: Arc::clone(&history_calls),
        });
        let mut skill = make_skill("peek", &["history"]);
        skill.tools[0].kind = "builtin".to_string();
        skill.tools[0].target = Some("sessions_history".to_string());
        let security = Arc::new(crate::security::SecurityPolicy::default());
        let send_security = Arc::clone(&security);
        let build = |delegate: Option<Arc<crate::tools::DelegateTool>>,
                     registered: Arc<dyn Tool>| {
            let alias = crate::ports::skills::TestBuiltinAliasTool::new(
                "peek",
                &skill.tools[0],
                Arc::clone(&history),
                HashMap::new(),
            );
            let pipeline = crate::tools::PipelineTool::with_access_policy(
                zeroclaw_config::schema::PipelineConfig {
                    enabled: true,
                    allowed_tools: vec!["sessions_history".to_string()],
                    ..zeroclaw_config::schema::PipelineConfig::default()
                },
                vec![Arc::clone(&history)],
                None,
            );
            let tools: Vec<Box<dyn Tool>> = vec![
                Box::new(crate::tools::ArcToolRef(Arc::clone(&history))),
                Box::new(zeroclaw_tools::sessions::SessionsListTool::new(Arc::clone(
                    &sessions,
                ))),
                Box::new(zeroclaw_tools::sessions::SessionsSendTool::new(
                    Arc::clone(&sessions),
                    Arc::clone(&send_security),
                )),
                Box::new(zeroclaw_tools::sessions::SessionsCurrentTool::new(
                    Arc::clone(&sessions),
                )),
                Box::new(alias),
                Box::new(pipeline),
                Box::new(crate::tools::ArcToolRef(registered)),
            ];
            Agent::builder()
                .model_provider(Box::new(MockModelProvider {
                    responses: Mutex::new(vec![]),
                }))
                .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    tools,
                ))
                .skills(vec![skill.clone()])
                .delegate_tool(delegate)
                .memory(Arc::new(zeroclaw_memory::NoneMemory::new("none")))
                .observer(Arc::new(crate::observability::NoopObserver {}))
                .tool_dispatcher(Box::new(NativeToolDispatcher))
                .workspace_dir(std::path::PathBuf::from("/tmp"))
                .build()
                .expect("agent builds")
        };

        let delegate = Arc::new(crate::tools::DelegateTool::new(
            HashMap::new(),
            None,
            Arc::clone(&security),
        ));
        let mut agent = build(
            Some(Arc::clone(&delegate)),
            delegate.clone() as Arc<dyn Tool>,
        );
        let alias_name = crate::ports::skills::composed_tool_name("peek", "history");
        let steps = serde_json::json!({"steps": [{"tool": "sessions_history", "args": {}}]});
        let entry_points = [
            "sessions_history",
            alias_name.as_str(),
            crate::tools::PipelineTool::NAME,
        ];
        // Control: each entry point reaches the session-data tool.
        for name in entry_points {
            let outcome = agent.dispatch_tool_for_test(name, steps.clone()).await;
            assert!(outcome.success, "{name}: {}", outcome.output);
        }
        assert_eq!(history_calls.load(Ordering::SeqCst), entry_points.len());

        agent.withhold_unrestricted_tools();
        let mut names = agent.tool_names();
        names.sort_unstable();
        assert_eq!(names, vec!["delegate", "sessions_current"]);
        assert!(delegate.withholds_unrestricted_tools());
        for name in entry_points {
            let outcome = agent.dispatch_tool_for_test(name, steps.clone()).await;
            assert!(!outcome.success, "{name}: {}", outcome.output);
        }
        assert_eq!(history_calls.load(Ordering::SeqCst), entry_points.len());

        let unbound: Arc<dyn Tool> = Arc::new(crate::tools::DelegateTool::new(
            HashMap::new(),
            None,
            security,
        ));
        let mut agent = build(None, unbound);
        agent.withhold_unrestricted_tools();
        assert_eq!(agent.tool_names(), vec!["sessions_current"]);
    }

    #[tokio::test]
    async fn principal_poisoned_activated_set_is_pruned_before_dispatch() {
        let mut agent = blank_input_agent(Box::new(MockModelProvider {
            responses: Mutex::new(vec![]),
        }));
        let activated = Arc::new(std::sync::Mutex::new(crate::tools::ActivatedToolSet::new()));
        for name in ["mcp__keep", "mcp__revoke"] {
            activated
                .lock()
                .unwrap()
                .activate(name.into(), Arc::new(NamedMockTool::new(name)));
        }
        agent.activated_tools = Some(Arc::clone(&activated));
        assert!(
            agent
                .dispatch_tool_for_test("mcp__revoke", serde_json::json!({}))
                .await
                .success
        );
        let poison = Arc::clone(&activated);
        assert!(
            std::thread::spawn(move || {
                let _guard = poison.lock().unwrap();
                panic!("test poison");
            })
            .join()
            .is_err()
        );
        assert!(activated.is_poisoned());
        agent.narrow_to_principal_tools(Some(&["mcp__keep".into()]));
        assert!(
            agent
                .dispatch_tool_for_test("mcp__keep", serde_json::json!({}))
                .await
                .success
        );
        assert!(
            !agent
                .dispatch_tool_for_test("mcp__revoke", serde_json::json!({}))
                .await
                .success
        );
        assert!(
            !activated
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_activated("mcp__revoke")
        );
    }

    #[tokio::test]
    async fn turn_without_tools_returns_text() {
        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                text: Some("hello".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            }]),
        });

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(XmlToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let response = agent.turn("hi").await.unwrap();
        assert_eq!(response, "hello");
    }

    #[tokio::test]
    async fn direct_agent_strict_tool_parsing_ignores_xml_dispatcher_calls() {
        let provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                text: Some(
                    r#"<tool_call>{"name":"echo","arguments":{"value":"ignored"}}</tool_call>"#
                        .into(),
                ),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            }]),
        });

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let calls = Arc::new(AtomicUsize::new(0));
        let agent_config = zeroclaw_config::schema::AliasedAgentConfig {
            resolved: zeroclaw_config::schema::ResolvedRuntime {
                strict_tool_parsing: true,
                ..Default::default()
            },
            ..zeroclaw_config::schema::AliasedAgentConfig::default()
        };
        let mut agent = Agent::builder()
            .model_provider(provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(CountingTool {
                    calls: Arc::clone(&calls),
                })],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(XmlToolDispatcher))
            .config(agent_config)
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let system_prompt = agent
            .build_system_prompt()
            .expect("system prompt should render");
        assert!(
            !system_prompt.contains("## Tools"),
            "strict parsing should not advertise text tool instructions"
        );
        assert!(
            !system_prompt.contains("<tool_call"),
            "strict parsing should not advertise XML tool calls"
        );

        let response = agent.turn("hi").await.unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(response.contains("<tool_call>"));
    }

    #[test]
    fn native_agent_prompt_omits_duplicate_tools_section() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let workspace = tempfile::TempDir::new().expect("temp dir");
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, workspace.path(), None)
                .expect("memory creation should succeed with valid config"),
        );
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});

        let native_agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(vec![]),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(Arc::clone(&mem))
            .observer(Arc::clone(&observer))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(workspace.path().to_path_buf())
            .build()
            .expect("agent builder should succeed with valid config");
        let native_prompt = native_agent.build_system_prompt().unwrap();
        assert!(!native_prompt.contains("## Tools"));
        assert!(!native_prompt.contains("echo"));

        let xml_agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(vec![]),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(XmlToolDispatcher))
            .workspace_dir(workspace.path().to_path_buf())
            .build()
            .expect("agent builder should succeed with valid config");
        let xml_prompt = xml_agent.build_system_prompt().unwrap();
        assert!(xml_prompt.contains("## Tools"));
        assert!(xml_prompt.contains("echo"));
        assert!(xml_prompt.contains("## Tool Use Protocol"));
    }

    #[test]
    fn approval_manager_policy_overrides_legacy_builder_autonomy() {
        let workspace = tempfile::TempDir::new().expect("temp dir");
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, workspace.path(), None)
                .expect("memory creation should succeed"),
        );
        let risk_profile = zeroclaw_config::schema::RiskProfileConfig {
            level: crate::security::AutonomyLevel::Full,
            always_ask: vec!["shell".into()],
            ..Default::default()
        };
        let manager = Arc::new(ApprovalManager::for_non_interactive(&risk_profile));

        let agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(vec![]),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(Arc::clone(&mem))
            .observer(Arc::new(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .prompt_builder(SystemPromptBuilder::with_defaults())
            .workspace_dir(workspace.path().to_path_buf())
            // Deliberately conflict with the manager to prove this restored
            // public builder method is only a managerless fallback.
            .autonomy_level(crate::security::AutonomyLevel::Supervised)
            .approval_manager(Some(manager))
            .build()
            .expect("agent builder should succeed");

        let prompt = agent.build_system_prompt().expect("prompt should render");
        assert!(
            prompt.contains("Full autonomy auto-approves tools")
                && prompt.contains("shell")
                && prompt.contains("still require operator approval"),
            "manager-owned Full/always_ask policy must win: {prompt}"
        );
        assert!(
            !prompt.contains("Ask for approval when the runtime policy requires it"),
            "legacy Supervised fallback must not override the manager: {prompt}"
        );

        let managerless = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(vec![]),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(mem)
            .observer(Arc::new(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .prompt_builder(SystemPromptBuilder::with_defaults())
            .workspace_dir(workspace.path().to_path_buf())
            .autonomy_level(crate::security::AutonomyLevel::Full)
            .build()
            .expect("managerless agent builder should succeed");
        let prompt = managerless
            .build_system_prompt()
            .expect("managerless prompt should render");
        assert!(
            prompt.contains("Full autonomy auto-approves tools")
                && prompt.contains("No tools are listed in `always_ask`"),
            "legacy builder fallback must still render Full autonomy: {prompt}"
        );
    }

    mod surface2_tests {
        use super::*;
        use crate::agent::dispatcher::{NativeToolDispatcher, XmlToolDispatcher};

        /// Marker text produced by the section-based prompt builder when tools
        /// are advertised as XML/text instructions rather than native tool specs.
        const XML_TOOLS_MARKER: &str = "## Tools";
        type CapturedTranscripts = Arc<Mutex<Vec<Vec<ChatMessage>>>>;

        /// Test provider that captures the provider-visible transcript and
        /// reports a configurable native-tool capability.
        struct CapturingModelProvider {
            responses: Mutex<Vec<zeroclaw_providers::ChatResponse>>,
            supports_native: bool,
            captured_messages: CapturedTranscripts,
            captured_tool_specs: Option<Arc<Mutex<Vec<Vec<crate::tools::ToolSpec>>>>>,
        }

        #[async_trait]
        impl ModelProvider for CapturingModelProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> Result<String> {
                Ok("ok".into())
            }

            async fn chat(
                &self,
                request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> Result<zeroclaw_providers::ChatResponse> {
                self.captured_messages
                    .lock()
                    .push(request.messages.to_vec());
                if let Some(specs) = &self.captured_tool_specs {
                    specs
                        .lock()
                        .push(request.tools.unwrap_or_default().to_vec());
                }
                let mut guard = self.responses.lock();
                if guard.is_empty() {
                    return Ok(zeroclaw_providers::ChatResponse {
                        text: Some("done".into()),
                        tool_calls: vec![],
                        usage: None,
                        reasoning_content: None,
                    });
                }
                Ok(guard.remove(0))
            }

            fn supports_native_tools(&self) -> bool {
                self.supports_native
            }
        }

        impl ::zeroclaw_api::attribution::Attributable for CapturingModelProvider {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "CapturingModelProvider"
            }
        }

        fn capturing_provider(
            supports_native: bool,
        ) -> (Box<dyn ModelProvider>, CapturedTranscripts) {
            let captured: CapturedTranscripts = Arc::new(Mutex::new(Vec::new()));
            (
                Box::new(CapturingModelProvider {
                    responses: Mutex::new(vec![]),
                    supports_native,
                    captured_messages: Arc::clone(&captured),
                    captured_tool_specs: None,
                }),
                captured,
            )
        }

        struct DeferredSchemaProbeTool {
            calls: Arc<AtomicUsize>,
        }

        zeroclaw_api::mock_tool_attribution!(DeferredSchemaProbeTool);

        #[async_trait]
        impl Tool for DeferredSchemaProbeTool {
            fn name(&self) -> &str {
                "builtin_probe"
            }

            fn description(&self) -> &str {
                "Probe an admitted built-in.\nFull deferred description sentinel."
            }

            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({
                    "type": "object",
                    "properties": {"probe_argument": {"type": "string"}},
                    "required": ["probe_argument"]
                })
            }

            async fn execute(&self, args: serde_json::Value) -> Result<crate::tools::ToolResult> {
                assert_eq!(args["probe_argument"], "selected value");
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(crate::tools::ToolResult {
                    success: true,
                    output: "deferred probe executed".into(),
                    error: None,
                })
            }
        }

        #[derive(Clone, Copy)]
        enum DeferredBuiltinRequestFlow {
            SearchFirst,
            Direct,
            SearchAndExecute,
        }

        async fn prove_deferred_builtin_provider_requests(
            supports_native: bool,
            flow: DeferredBuiltinRequestFlow,
        ) {
            use crate::tools::scoped::{ScopedAssembly, ScopedToolRegistry};
            use zeroclaw_config::schema::{AliasedAgentConfig, RuntimeProfileConfig};

            let workspace = tempfile::TempDir::new().expect("temp workspace");
            let calls = Arc::new(AtomicUsize::new(0));
            let probe = DeferredSchemaProbeTool {
                calls: Arc::clone(&calls),
            };
            let probe_spec = probe.spec();
            let eager_names = [
                "shell",
                "file_read",
                "file_write",
                "file_edit",
                "memory_recall",
                "memory_store",
            ];
            let mut raw_tools: Vec<Box<dyn Tool>> = eager_names
                .iter()
                .map(|name| Box::new(NamedMockTool::new(name)) as Box<dyn Tool>)
                .collect();
            raw_tools.push(Box::new(probe));
            raw_tools.push(Box::new(NamedMockTool::new("unselected_builtin")));

            let mut config = Config::default();
            config.runtime_profiles.insert(
                "deferred-test".into(),
                RuntimeProfileConfig {
                    deferred_builtin_tools: true,
                    ..RuntimeProfileConfig::default()
                },
            );
            config.agents.insert(
                "default".into(),
                AliasedAgentConfig {
                    runtime_profile: "deferred-test".into(),
                    ..AliasedAgentConfig::default()
                },
            );
            let security = Arc::new(crate::security::SecurityPolicy::default());
            let assembled = ScopedToolRegistry::assemble(ScopedAssembly {
                config: &config,
                agent_alias: "default",
                security: &security,
                built: crate::tools::AllToolsResult::from_prebuilt_tools(raw_tools),
                skills: &[],
                runtime: Arc::new(crate::platform::NativeRuntime::new()),
                caller_allowed: None,
                connect_mcp: false,
                connect_peripherals: false,
                exclude_memory: false,
                acp_delivery: false,
                list_deferred_mcp_specs: false,
                emit_assembly_logs: false,
                mcp_registry: None,
            })
            .await;
            let activated = assembled
                .activated_handle
                .clone()
                .expect("schema selection state");
            let search = assembled.tool_search_handle.clone();
            let captured: CapturedTranscripts = Arc::new(Mutex::new(Vec::new()));
            let captured_specs = Arc::new(Mutex::new(Vec::new()));
            let tool_response = |name: &str, arguments: serde_json::Value| {
                zeroclaw_providers::ChatResponse {
                    text: (!supports_native).then(|| {
                        format!("<tool_call>{{\"name\":\"{name}\",\"arguments\":{arguments}}}</tool_call>")
                    }),
                    tool_calls: if supports_native {
                        vec![zeroclaw_providers::ToolCall {
                            id: format!("call-{name}"),
                            name: name.into(),
                            arguments: arguments.to_string(),
                            extra_content: None,
                        }]
                    } else {
                        vec![]
                    },
                    usage: None,
                    reasoning_content: None,
                }
            };
            let search_response = tool_response(
                "tool_search",
                serde_json::json!({"query": "select:builtin_probe"}),
            );
            let execute_response = tool_response(
                "builtin_probe",
                serde_json::json!({"probe_argument": "selected value"}),
            );
            let responses = match flow {
                DeferredBuiltinRequestFlow::SearchFirst => {
                    vec![search_response, execute_response]
                }
                DeferredBuiltinRequestFlow::Direct => vec![execute_response],
                DeferredBuiltinRequestFlow::SearchAndExecute => {
                    assert!(!supports_native, "mixed batch exercises text parsing");
                    let mut response = search_response;
                    response.text = Some(format!(
                        "{}\n{}",
                        response.text.as_deref().unwrap(),
                        execute_response.text.as_deref().unwrap()
                    ));
                    vec![response]
                }
            };
            let provider = Box::new(CapturingModelProvider {
                responses: Mutex::new(responses),
                supports_native,
                captured_messages: Arc::clone(&captured),
                captured_tool_specs: Some(Arc::clone(&captured_specs)),
            });
            let mut agent = blank_input_agent(provider);
            agent.workspace_dir = workspace.path().to_path_buf();
            agent.agent_workspace_dir = workspace.path().to_path_buf();
            agent.tools = assembled.registry;
            agent.activated_tools = Some(Arc::clone(&activated));
            agent.tool_search = search;
            assert!(agent.tools.hidden_builtin_names().contains("builtin_probe"));

            assert_eq!(
                agent
                    .turn("select and run the built-in probe")
                    .await
                    .unwrap(),
                "done"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let requests = captured.lock();
            let specs = captured_specs.lock();
            let search_first = matches!(flow, DeferredBuiltinRequestFlow::SearchFirst);
            let selected = !matches!(flow, DeferredBuiltinRequestFlow::Direct);
            assert_eq!(
                agent.tools.hidden_builtin_names().contains("builtin_probe"),
                !selected
            );
            let expected_requests = if search_first { 3 } else { 2 };
            assert_eq!(requests.len(), expected_requests);
            assert_eq!(specs.len(), expected_requests);
            let initial_prompt = &requests[0]
                .iter()
                .find(|message| message.role == "system")
                .expect("provider receives system prompt")
                .content;
            assert!(initial_prompt.contains("builtin_probe - Probe an admitted built-in."));
            assert!(initial_prompt.contains("unselected_builtin - mock"));
            assert!(!initial_prompt.contains("probe_argument"));
            assert!(!initial_prompt.contains("Full deferred description sentinel."));

            if supports_native {
                for name in eager_names.into_iter().chain(["tool_search"]) {
                    assert!(
                        specs[0].iter().any(|spec| spec.name == name),
                        "eager schema {name}"
                    );
                }
                assert!(specs[0].iter().all(|spec| spec.name != "builtin_probe"));
                for request_specs in &specs[1..] {
                    if selected {
                        let selected = request_specs
                            .iter()
                            .find(|spec| spec.name == "builtin_probe")
                            .expect(
                                "selection exposes the complete native schema on the next request",
                            );
                        assert_eq!(selected.parameters, probe_spec.parameters);
                        assert_eq!(selected.description, probe_spec.description);
                    } else {
                        assert!(
                            request_specs
                                .iter()
                                .all(|spec| spec.name != "builtin_probe")
                        );
                    }
                    assert!(
                        request_specs
                            .iter()
                            .all(|spec| spec.name != "unselected_builtin")
                    );
                }
            } else {
                assert!(
                    specs.iter().all(Vec::is_empty),
                    "text providers receive no native specs"
                );
                for name in eager_names.into_iter().chain(["tool_search"]) {
                    assert!(
                        initial_prompt.contains(&format!("**{name}**")),
                        "eager text schema {name}"
                    );
                }
                assert!(!initial_prompt.contains("**builtin_probe**"));
            }

            let after_first_response = requests[1]
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(after_first_response.contains("<functions>"), selected);
            assert_eq!(
                after_first_response.contains("Full deferred description sentinel."),
                selected
            );
            if selected {
                assert!(after_first_response.contains("probe_argument"));
            }
            assert_eq!(
                after_first_response.contains("deferred probe executed"),
                !search_first
            );
            assert!(
                requests
                    .last()
                    .unwrap()
                    .iter()
                    .any(|message| message.content.contains("deferred probe executed"))
            );
            assert!(
                activated.lock().unwrap().get("builtin_probe").is_none(),
                "built-in selection must not create a second executable owner"
            );
        }

        #[tokio::test]
        async fn native_agent_requests_expose_builtin_schema_only_after_selection() {
            prove_deferred_builtin_provider_requests(true, DeferredBuiltinRequestFlow::SearchFirst)
                .await;
        }

        #[tokio::test]
        async fn text_agent_requests_receive_selected_builtin_schema_before_execution() {
            prove_deferred_builtin_provider_requests(
                false,
                DeferredBuiltinRequestFlow::SearchFirst,
            )
            .await;
        }

        #[tokio::test]
        async fn admitted_hidden_builtin_executes_before_schema_selection() {
            for supports_native in [true, false] {
                prove_deferred_builtin_provider_requests(
                    supports_native,
                    DeferredBuiltinRequestFlow::Direct,
                )
                .await;
            }
        }

        #[tokio::test]
        async fn text_agent_executes_hidden_builtin_in_tool_search_batch() {
            prove_deferred_builtin_provider_requests(
                false,
                DeferredBuiltinRequestFlow::SearchAndExecute,
            )
            .await;
        }

        #[test]
        fn dispatcher_selection_uses_the_selected_routes_tool_capability() {
            let (native_default, _) = capturing_provider(true);
            let (text_route, _) = capturing_provider(false);
            let router = zeroclaw_providers::router::RouterModelProvider::new(
                "test",
                vec![
                    ("default".to_string(), native_default),
                    ("text".to_string(), text_route),
                ],
                vec![(
                    "text".to_string(),
                    zeroclaw_providers::router::Route {
                        provider_name: "text".to_string(),
                        model: "text-model".to_string(),
                    },
                )],
                "native-model".to_string(),
            );
            let config = zeroclaw_config::schema::AliasedAgentConfig::default();

            assert!(
                tool_dispatcher_for_provider(&config, &router, "native-model")
                    .should_send_tool_specs(),
                "the default native route must select the native dispatcher"
            );
            assert!(
                !tool_dispatcher_for_provider(&config, &router, "hint:text")
                    .should_send_tool_specs(),
                "the hinted text-only route must select the XML dispatcher"
            );
        }

        fn test_agent_with_provider(
            provider: Box<dyn ModelProvider>,
            tools: Vec<Box<dyn Tool>>,
        ) -> Agent {
            test_agent_with_provider_and_multimodal(provider, tools, None, None)
        }

        fn test_agent_with_provider_and_multimodal(
            provider: Box<dyn ModelProvider>,
            tools: Vec<Box<dyn Tool>>,
            tool_dispatcher: Option<Box<dyn ToolDispatcher>>,
            multimodal_config: Option<zeroclaw_config::schema::MultimodalConfig>,
        ) -> Agent {
            let memory_cfg = zeroclaw_config::schema::MemoryConfig {
                backend: "none".into(),
                ..zeroclaw_config::schema::MemoryConfig::default()
            };
            let workspace = tempfile::TempDir::new().expect("temp dir");
            let mem: Arc<dyn Memory> = Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, workspace.path(), None)
                    .expect("memory creation should succeed"),
            );
            let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
            let mut builder = Agent::builder()
                .model_provider(provider)
                .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    tools,
                ))
                .memory(mem)
                .observer(observer)
                .workspace_dir(workspace.path().to_path_buf());
            if let Some(dispatcher) = tool_dispatcher {
                builder = builder.tool_dispatcher(dispatcher);
            } else {
                builder = builder.tool_dispatcher(Box::new(NativeToolDispatcher));
            }
            if let Some(mm) = multimodal_config {
                builder = builder.multimodal_config(mm);
            }
            builder.build().expect("agent builder should succeed")
        }

        /// Builds an Agent over a temp workspace holding a `MEMORY.md` sentinel
        /// and a `SOUL.md` control, at the given `exclude_memory` setting, and
        /// returns its assembled system prompt.
        fn system_prompt_with_memory_sentinel(exclude_memory: bool) -> String {
            let workspace = tempfile::TempDir::new().expect("temp dir");
            std::fs::write(
                workspace.path().join("MEMORY.md"),
                "MEMORY_MD_SENTINEL_9341",
            )
            .expect("write MEMORY.md");
            std::fs::write(workspace.path().join("SOUL.md"), "SOUL_MD_CONTROL_9341")
                .expect("write SOUL.md");

            let memory_cfg = zeroclaw_config::schema::MemoryConfig {
                backend: "none".into(),
                ..zeroclaw_config::schema::MemoryConfig::default()
            };
            let mem: Arc<dyn Memory> = Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, workspace.path(), None)
                    .expect("memory creation should succeed"),
            );
            let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
            let agent = Agent::builder()
                .model_provider(Box::new(MockModelProvider {
                    responses: Mutex::new(vec![]),
                }))
                .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![Box::new(MockTool)],
                ))
                .memory(mem)
                .observer(observer)
                .tool_dispatcher(Box::new(NativeToolDispatcher))
                .workspace_dir(workspace.path().to_path_buf())
                .agent_workspace_dir(workspace.path().to_path_buf())
                .exclude_memory(exclude_memory)
                .build()
                .expect("agent builder should succeed");

            agent
                .build_system_prompt_with_dispatcher(&NativeToolDispatcher as &dyn ToolDispatcher)
                .expect("system prompt builds")
        }

        /// `exclude_memory: true` is the ACP / isolated-session policy. It
        /// already strips memory tools, installs `NoneMemory` and forces
        /// `auto_save` off; it must also keep curated `MEMORY.md` *content* out
        /// of the provider-visible system prompt, otherwise the "persistent
        /// memory isolated" copy is a claim the prompt path violates.
        #[test]
        fn build_system_prompt_omits_memory_md_when_exclude_memory() {
            let prompt = system_prompt_with_memory_sentinel(true);

            assert!(
                !prompt.contains("MEMORY_MD_SENTINEL_9341"),
                "MEMORY.md must not reach the ACP system prompt"
            );
            assert!(
                prompt.contains("SOUL_MD_CONTROL_9341"),
                "other personality files must still load under exclude_memory"
            );
        }

        /// Chat sessions (`exclude_memory: false`) are unchanged.
        #[test]
        fn build_system_prompt_includes_memory_md_without_exclude_memory() {
            let prompt = system_prompt_with_memory_sentinel(false);

            assert!(
                prompt.contains("MEMORY_MD_SENTINEL_9341"),
                "MEMORY.md must still reach the Chat system prompt"
            );
            assert!(
                prompt.contains("SOUL_MD_CONTROL_9341"),
                "SOUL.md must still reach the Chat system prompt"
            );
        }

        /// The system prompt heads the provider's cached prefix, so a
        /// personality-file edit between turns must not change it for a live
        /// session. Before the fix every turn re-read `AGENTS.md`, and the
        /// second request below carried the edited text.
        #[tokio::test]
        async fn personality_edit_mid_session_keeps_system_prompt_byte_stable() {
            let workspace = tempfile::TempDir::new().expect("temp dir");
            let agents_md = workspace.path().join("AGENTS.md");
            std::fs::write(&agents_md, "RULES_V1_11696").expect("write AGENTS.md");
            let (provider, captured) = capturing_provider(true);
            let memory_cfg = zeroclaw_config::schema::MemoryConfig {
                backend: "none".into(),
                ..zeroclaw_config::schema::MemoryConfig::default()
            };
            let mem: Arc<dyn Memory> = Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, workspace.path(), None)
                    .expect("memory creation should succeed"),
            );
            let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
            let mut agent = Agent::builder()
                .model_provider(provider)
                .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![Box::new(MockTool)],
                ))
                .memory(mem)
                .observer(observer)
                .tool_dispatcher(Box::new(NativeToolDispatcher))
                .workspace_dir(workspace.path().to_path_buf())
                .agent_workspace_dir(workspace.path().to_path_buf())
                .build()
                .expect("agent builder should succeed");

            let system_of = |request: &Vec<ChatMessage>| {
                request
                    .iter()
                    .find(|message| message.role == "system")
                    .expect("provider-visible system prompt")
                    .content
                    .clone()
            };

            let (event_tx, _event_rx) = tokio::sync::mpsc::channel(64);
            agent
                .turn_streamed("first", event_tx, None)
                .await
                .expect("first turn");
            std::fs::write(&agents_md, "RULES_V2_11696").expect("edit AGENTS.md");
            let (event_tx, _event_rx) = tokio::sync::mpsc::channel(64);
            agent
                .turn_streamed("second", event_tx, None)
                .await
                .expect("second turn");

            let (first, second) = {
                let captured = captured.lock();
                assert_eq!(captured.len(), 2, "one provider request per turn");
                (system_of(&captured[0]), system_of(&captured[1]))
            };
            assert!(first.contains("RULES_V1_11696"), "turn 1 reads the file");
            assert_eq!(
                first, second,
                "a mid-session AGENTS.md edit must not change the cached system prompt"
            );

            // The explicit reload picks the edit up, and says it did.
            assert!(agent.reload_personality().expect("reload"), "edit detected");
            assert!(
                !agent.reload_personality().expect("second reload"),
                "an unchanged file reports no change"
            );
            let (event_tx, _event_rx) = tokio::sync::mpsc::channel(64);
            agent
                .turn_streamed("third", event_tx, None)
                .await
                .expect("third turn");
            let third = system_of(&captured.lock()[2]);
            assert!(third.contains("RULES_V2_11696"), "reload applies the edit");
            assert!(!third.contains("RULES_V1_11696"));
        }

        #[tokio::test]
        async fn streamed_agent_caps_fully_assembled_system_prompt_on_every_turn() {
            let (provider, captured) = capturing_provider(false);
            let mut agent = test_agent_with_provider(provider, vec![Box::new(MockTool)]);
            agent.config.resolved.compact_context = true;
            agent.config.resolved.max_system_prompt_chars = 4_000;
            // MCP/tool guidance is appended after the base identity prompt.
            // The cap must cover this tail, even when the dispatcher switches
            // from native to XML tool instructions at the turn boundary.
            agent.mcp_pinned = vec![zeroclaw_tools::mcp_context::PinnedResourceBlock {
                key: "docs__large".into(),
                rendered: format!("<mcp-resource>{}</mcp-resource>", "界".repeat(5_000)),
            }];
            let assert_capped = |prompt: &str| {
                assert_eq!(prompt.chars().count(), 4_000);
                assert!(prompt.ends_with(crate::agent::prompt::TIMESTAMP_ORIENTATION));
                assert_eq!(
                    prompt
                        .matches(crate::agent::prompt::TIMESTAMP_ORIENTATION)
                        .count(),
                    1,
                    "the capped prompt must not repeat the timestamp orientation"
                );
                assert!(prompt.contains("## Project Context"));
            };

            let initial = agent.build_system_prompt().expect("initial prompt");
            assert_capped(&initial);
            agent.history = vec![ConversationMessage::Chat(ChatMessage::system(initial))];
            agent.set_tool_dispatcher(Box::new(XmlToolDispatcher));
            let ConversationMessage::Chat(rebuilt) = &agent.history[0] else {
                panic!("rebuilt system prompt must be a chat message");
            };
            assert_capped(&rebuilt.content);
            assert!(rebuilt.content.contains(XML_TOOLS_MARKER));

            for message in ["first", "follow-up"] {
                let (event_tx, _event_rx) = tokio::sync::mpsc::channel(64);
                agent
                    .turn_streamed(message, event_tx, None)
                    .await
                    .expect("streamed Agent turn should succeed");
            }
            let captured = captured.lock();
            assert_eq!(captured.len(), 2);
            for request in captured.iter() {
                let system = request
                    .iter()
                    .find(|message| message.role == "system")
                    .expect("provider-visible system prompt");
                assert_capped(&system.content);
                assert!(system.content.contains(XML_TOOLS_MARKER));
            }
        }

        #[tokio::test]
        async fn streamed_agent_request_pairs_timestamp_orientation_with_labeled_user_text() {
            let (provider, captured) = capturing_provider(true);
            let mut agent = test_agent_with_provider(provider, Vec::new());
            let (event_tx, _event_rx) = tokio::sync::mpsc::channel(64);

            agent
                .turn_streamed_with_steering_state("hi from zerocode", event_tx, None, None)
                .await
                .expect("streamed Agent turn should succeed");

            let captured = captured.lock();
            let first_request = captured.first().expect("provider request captured");
            let system = first_request
                .iter()
                .find(|message| message.role == "system")
                .expect("system prompt");
            let user = first_request
                .iter()
                .find(|message| message.role == "user")
                .expect("user message");

            assert!(
                system
                    .content
                    .contains("timestamp metadata added by the runtime"),
                "Agent prompt must explain its runtime-owned user envelope"
            );
            assert!(
                user.content.starts_with("[CURRENT DATE & TIME:")
                    && user.content.ends_with("\n\nhi from zerocode"),
                "provider must receive the labeled envelope and original text: {}",
                user.content
            );
        }

        #[test]
        fn build_system_prompt_with_dispatcher_reflects_dispatcher_mode() {
            let workspace = tempfile::TempDir::new().expect("temp dir");
            let memory_cfg = zeroclaw_config::schema::MemoryConfig {
                backend: "none".into(),
                ..zeroclaw_config::schema::MemoryConfig::default()
            };
            let mem: Arc<dyn Memory> = Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, workspace.path(), None)
                    .expect("memory creation should succeed"),
            );
            let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
            let agent = Agent::builder()
                .model_provider(Box::new(MockModelProvider {
                    responses: Mutex::new(vec![]),
                }))
                .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![Box::new(MockTool)],
                ))
                .memory(mem)
                .observer(observer)
                .tool_dispatcher(Box::new(NativeToolDispatcher))
                .workspace_dir(workspace.path().to_path_buf())
                .build()
                .expect("agent builder should succeed");

            let native_prompt = agent
                .build_system_prompt_with_dispatcher(&NativeToolDispatcher as &dyn ToolDispatcher)
                .unwrap();
            assert!(
                !native_prompt.contains(XML_TOOLS_MARKER),
                "native dispatcher must not emit XML tool listing"
            );

            let xml_prompt = agent
                .build_system_prompt_with_dispatcher(&XmlToolDispatcher as &dyn ToolDispatcher)
                .unwrap();
            assert!(
                xml_prompt.contains(XML_TOOLS_MARKER),
                "xml dispatcher must emit XML tool listing"
            );
        }

        #[test]
        fn rebuild_system_prompt_switches_to_xml_when_active_provider_non_native() {
            let (provider, _) = capturing_provider(true);
            let mut agent = test_agent_with_provider(provider, vec![Box::new(MockTool)]);

            // Seed a native-style system prompt as if the agent was built
            // against a native-capable base provider.
            let native_prompt = agent
                .build_system_prompt_with_dispatcher(&NativeToolDispatcher as &dyn ToolDispatcher)
                .unwrap();
            agent.history = vec![ConversationMessage::Chat(ChatMessage::system(
                native_prompt,
            ))];

            // Active provider for this turn does not support native tools.
            agent
                .rebuild_system_prompt_for_dispatcher(&XmlToolDispatcher)
                .expect("rebuild should succeed");

            let prompt = match &agent.history[0] {
                ConversationMessage::Chat(msg) => msg.content.clone(),
                _ => panic!("history[0] should be a chat message"),
            };
            assert!(
                prompt.contains(XML_TOOLS_MARKER),
                "prompt must be rebuilt with XML tool listing"
            );
        }

        #[test]
        fn rebuild_system_prompt_switches_to_native_when_active_provider_native() {
            let (provider, _) = capturing_provider(false);
            let mut agent = test_agent_with_provider(provider, vec![Box::new(MockTool)]);

            let xml_prompt = agent
                .build_system_prompt_with_dispatcher(&XmlToolDispatcher as &dyn ToolDispatcher)
                .unwrap();
            agent.history = vec![ConversationMessage::Chat(ChatMessage::system(xml_prompt))];

            // Active provider for this turn supports native tools.
            agent
                .rebuild_system_prompt_for_dispatcher(&NativeToolDispatcher)
                .expect("rebuild should succeed");

            let prompt = match &agent.history[0] {
                ConversationMessage::Chat(msg) => msg.content.clone(),
                _ => panic!("history[0] should be a chat message"),
            };
            assert!(
                !prompt.contains(XML_TOOLS_MARKER),
                "prompt must be rebuilt without XML tool listing"
            );
        }

        #[tokio::test]
        async fn turn_uses_active_provider_tool_mode_for_transcript() {
            let (provider, captured) = capturing_provider(false);
            let mut agent = test_agent_with_provider(provider, vec![Box::new(MockTool)]);

            // The base provider does not support native tools, so the active
            // provider resolved by the turn path must be non-native. The
            // provider-visible transcript should reflect that.
            agent.turn("hello").await.expect("turn should succeed");

            let messages = captured.lock();
            let first_call = messages
                .first()
                .expect("provider should have received a request");
            let system = first_call
                .iter()
                .find(|m| m.role == "system")
                .expect("transcript must contain a system message");
            assert!(
                system.content.contains(XML_TOOLS_MARKER),
                "system prompt must advertise XML tools when active provider is non-native"
            );
        }

        #[tokio::test]
        async fn turn_streamed_uses_active_provider_tool_mode_for_transcript() {
            let (provider, captured) = capturing_provider(false);
            let mut agent = test_agent_with_provider(provider, vec![Box::new(MockTool)]);
            let (event_tx, _event_rx) = tokio::sync::mpsc::channel(16);

            agent
                .turn_streamed("hello", event_tx, None)
                .await
                .expect("streamed turn should succeed");

            let messages = captured.lock();
            let first_call = messages
                .first()
                .expect("provider should have received a request");
            let system = first_call
                .iter()
                .find(|m| m.role == "system")
                .expect("transcript must contain a system message");
            assert!(
                system.content.contains(XML_TOOLS_MARKER),
                "streamed system prompt must advertise XML tools when active provider is non-native"
            );
        }

        #[tokio::test]
        async fn turn_rebuilds_prompt_for_vision_routed_xml_provider() {
            // Base provider supports native tools but not vision. The configured
            // vision provider is a custom OpenAI-compatible endpoint: it supports
            // vision but not native tools.
            let (base_provider, _captured) = capturing_provider(true);
            let mm_config = zeroclaw_config::schema::MultimodalConfig {
                vision_model_provider: Some("custom:http://127.0.0.1:9".into()),
                ..Default::default()
            };
            let mut agent = test_agent_with_provider_and_multimodal(
                base_provider,
                vec![Box::new(MockTool)],
                Some(Box::new(NativeToolDispatcher)),
                Some(mm_config),
            );

            let msg = "describe this image [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC]";

            // The vision provider will fail to connect to localhost:9, but the
            // prompt rebuild and provider-visible transcript happen before the
            // network call.
            let result = agent.turn(msg).await;
            assert!(
                result.is_err(),
                "vision provider chat should fail to connect"
            );

            let system_content = match &agent.history[0] {
                ConversationMessage::Chat(m) => m.content.clone(),
                _ => panic!("history[0] should be a chat message"),
            };
            assert!(
                system_content.contains(XML_TOOLS_MARKER),
                "stored system prompt must be rebuilt for XML vision provider"
            );

            let provider_messages = XmlToolDispatcher.to_provider_messages(&agent.history);
            let system = provider_messages
                .iter()
                .find(|m| m.role == "system")
                .expect("transcript must contain a system message");
            assert!(
                system.content.contains(XML_TOOLS_MARKER),
                "provider-visible transcript must advertise XML tools for vision provider"
            );
        }

        #[tokio::test]
        async fn turn_streamed_rebuilds_prompt_for_vision_routed_native_provider() {
            // Base provider does not support native tools or vision. The
            // configured vision provider is an Anthropic-compatible endpoint:
            // it supports both vision and native tools.
            let (base_provider, _captured) = capturing_provider(false);
            let mm_config = zeroclaw_config::schema::MultimodalConfig {
                vision_model_provider: Some("anthropic-custom:http://127.0.0.1:9".into()),
                ..Default::default()
            };
            let mut agent = test_agent_with_provider_and_multimodal(
                base_provider,
                vec![Box::new(MockTool)],
                Some(Box::new(XmlToolDispatcher)),
                Some(mm_config),
            );

            let msg = "describe this image [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC]";
            let (event_tx, _event_rx) = tokio::sync::mpsc::channel(16);

            let result = agent.turn_streamed(msg, event_tx, None).await;
            assert!(
                result.is_err(),
                "vision provider chat should fail to connect"
            );

            let system_content = match &agent.history[0] {
                ConversationMessage::Chat(m) => m.content.clone(),
                _ => panic!("history[0] should be a chat message"),
            };
            assert!(
                !system_content.contains(XML_TOOLS_MARKER),
                "stored system prompt must be rebuilt for native vision provider"
            );

            let provider_messages = NativeToolDispatcher.to_provider_messages(&agent.history);
            let system = provider_messages
                .iter()
                .find(|m| m.role == "system")
                .expect("transcript must contain a system message");
            assert!(
                !system.content.contains(XML_TOOLS_MARKER),
                "provider-visible transcript must advertise native tools for vision provider"
            );
        }
    }

    #[tokio::test]
    async fn turn_with_native_dispatcher_handles_tool_results_variant() {
        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![
                zeroclaw_providers::ChatResponse {
                    text: Some(String::new()),
                    tool_calls: vec![zeroclaw_providers::ToolCall {
                        id: "tc1".into(),
                        name: "echo".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                    usage: None,
                    reasoning_content: None,
                },
                zeroclaw_providers::ChatResponse {
                    text: Some("done".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                },
            ]),
        });

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let response = agent.turn("hi").await.unwrap();
        assert_eq!(response, "done");
        assert!(
            agent
                .history()
                .iter()
                .any(|msg| matches!(msg, ConversationMessage::ToolResults(_)))
        );
    }

    #[tokio::test]
    async fn turn_routes_with_hint_when_query_classification_matches() {
        let seen_models = Arc::new(Mutex::new(Vec::new()));
        let model_provider = Box::new(ModelCaptureModelProvider {
            responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                text: Some("classified".into()),
                tool_calls: vec![],
                usage: Some(zeroclaw_providers::traits::TokenUsage {
                    input_tokens: Some(100),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    output_tokens: Some(20),
                }),
                reasoning_content: None,
            }]),
            seen_models: seen_models.clone(),
        });

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let model_route_resolver = Arc::new(zeroclaw_providers::router::ModelRouteResolver::new(
            vec![(
                "fast".to_string(),
                zeroclaw_providers::router::Route {
                    provider_name: "anthropic.fast".to_string(),
                    model: "anthropic/claude-haiku-4-5".to_string(),
                },
            )],
            "custom.default".to_string(),
            "default-model".to_string(),
        ));
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .classification_config(zeroclaw_config::schema::QueryClassificationConfig {
                enabled: true,
                rules: vec![zeroclaw_config::schema::ClassificationRule {
                    hint: "fast".to_string(),
                    keywords: vec!["quick".to_string()],
                    patterns: vec![],
                    min_length: None,
                    max_length: None,
                    priority: 10,
                }],
            })
            .model_route_resolver(model_route_resolver)
            .build()
            .expect("agent builder should succeed with valid config");
        let resolved_routes = Arc::new(Mutex::new(Vec::new()));
        let resolved_routes_capture = Arc::clone(&resolved_routes);
        agent.context_limits_resolver = Some(Arc::new(move |provider, model| {
            resolved_routes_capture
                .lock()
                .push((provider.to_string(), model.to_string()));
            zeroclaw_config::schema::ResolvedContextLimits {
                model_context_window: 200_000,
                context_token_budget: 160_000,
                model_context_window_source:
                    zeroclaw_config::schema::ModelContextWindowSource::Configured,
            }
        }));

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);
        let outcome = agent
            .turn_streamed_with_steering_state("quick summary please", event_tx, None, None)
            .await
            .unwrap();
        assert_eq!(outcome.response, "classified");
        assert_eq!(outcome.provider_name, "anthropic.fast");
        assert_eq!(outcome.model, "anthropic/claude-haiku-4-5");
        let seen = seen_models.lock();
        assert_eq!(seen.as_slice(), &["hint:fast".to_string()]);
        assert_eq!(
            resolved_routes.lock().as_slice(),
            &[(
                "anthropic.fast".to_string(),
                "anthropic/claude-haiku-4-5".to_string(),
            )]
        );
        let usage = std::iter::from_fn(|| event_rx.try_recv().ok())
            .find(|event| matches!(event, TurnEvent::Usage { .. }))
            .expect("the routed call should emit usage");
        assert!(matches!(
            usage,
            TurnEvent::Usage {
                context_token_budget: Some(160_000),
                model_context_window: Some(200_000),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn streamed_hint_keeps_resolved_route_identity_without_usage_chain() {
        struct HintedStreamingProvider;

        impl zeroclaw_api::attribution::Attributable for HintedStreamingProvider {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Provider(
                    zeroclaw_api::attribution::ProviderKind::Model(
                        zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }

            fn alias(&self) -> &str {
                "anthropic.fast"
            }
        }

        #[async_trait]
        impl ModelProvider for HintedStreamingProvider {
            async fn chat_with_system(
                &self,
                _system: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> Result<String> {
                anyhow::bail!("this fixture must use streaming")
            }

            fn supports_streaming(&self) -> bool {
                true
            }

            fn stream_chat(
                &self,
                _request: ChatRequest<'_>,
                model: &str,
                _temperature: Option<f64>,
                _options: zeroclaw_providers::traits::StreamOptions,
            ) -> futures_util::stream::BoxStream<
                'static,
                zeroclaw_providers::traits::StreamResult<zeroclaw_providers::traits::StreamEvent>,
            > {
                use zeroclaw_providers::traits::{StreamChunk, StreamEvent};
                assert_eq!(model, "hint:fast");
                Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::TextDelta(StreamChunk::delta("classified"))),
                    Ok(StreamEvent::Final),
                ]))
            }
        }

        let provider = Box::new(HintedStreamingProvider);
        let mut agent = blank_input_agent(provider);
        agent.classification_config = zeroclaw_config::schema::QueryClassificationConfig {
            enabled: true,
            rules: vec![zeroclaw_config::schema::ClassificationRule {
                hint: "fast".to_string(),
                keywords: vec!["quick".to_string()],
                patterns: vec![],
                min_length: None,
                max_length: None,
                priority: 10,
            }],
        };
        agent.model_route_resolver = Arc::new(zeroclaw_providers::router::ModelRouteResolver::new(
            vec![(
                "fast".to_string(),
                zeroclaw_providers::router::Route {
                    provider_name: "anthropic.fast".to_string(),
                    model: "anthropic/claude-haiku-4-5".to_string(),
                },
            )],
            "custom.default".to_string(),
            "default-model".to_string(),
        ));
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel(32);
        let outcome = agent
            .turn_streamed_with_steering_state("quick summary please", event_tx, None, None)
            .await
            .expect("hinted streamed turn completes");

        assert_eq!(outcome.response, "classified");
        assert_eq!(outcome.provider_name, "anthropic.fast");
        assert_eq!(outcome.model, "anthropic/claude-haiku-4-5");
    }

    #[tokio::test]
    async fn agent_turn_entry_points_apply_effort_route_and_attempt_boundary() {
        use zeroclaw_config::scattered_types::CloudEscalationPolicy;

        let (mut simple_agent, simple_observations) =
            effort_routing_test_agent(CloudEscalationPolicy::Auto, effort_routing_test_routes());
        assert_eq!(simple_agent.turn("hi").await.unwrap(), "done");
        assert_eq!(
            simple_observations.lock().as_slice(),
            &[EffortRoutingProbe {
                model: "hint:local".into(),
                local_allowed: true,
                cloud_allowed: false,
            }]
        );

        let (mut complex_agent, complex_observations) =
            effort_routing_test_agent(CloudEscalationPolicy::Auto, effort_routing_test_routes());
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel(128);
        assert_eq!(
            complex_agent
                .turn_streamed(
                    "Please analyze and compare these architecture tradeoffs.",
                    event_tx,
                    None,
                )
                .await
                .unwrap()
                .0,
            "done"
        );
        assert_eq!(
            complex_observations.lock().as_slice(),
            &[EffortRoutingProbe {
                model: "hint:cloud".into(),
                local_allowed: true,
                cloud_allowed: true,
            }]
        );

        let (mut local_only_agent, local_only_observations) =
            effort_routing_test_agent(CloudEscalationPolicy::Never, effort_routing_test_routes());
        assert_eq!(
            local_only_agent
                .turn("Please analyze and compare these architecture tradeoffs.")
                .await
                .unwrap(),
            "done"
        );
        assert_eq!(
            local_only_observations.lock().as_slice(),
            &[EffortRoutingProbe {
                model: "hint:local".into(),
                local_allowed: true,
                cloud_allowed: false,
            }]
        );

        let (mut manual_agent, manual_observations) =
            effort_routing_test_agent(CloudEscalationPolicy::Auto, effort_routing_test_routes());
        manual_agent.set_model_name("operator-model".into());
        manual_agent.disable_automatic_model_routing();
        assert_eq!(manual_agent.turn("hi").await.unwrap(), "done");
        assert_eq!(
            manual_observations.lock().as_slice(),
            &[EffortRoutingProbe {
                model: "operator-model".into(),
                local_allowed: true,
                cloud_allowed: true,
            }]
        );
    }

    #[tokio::test]
    async fn agent_turn_preserves_admitted_native_tool_history_across_turns() {
        assert_admitted_native_tool_history_across_turns(false).await;
    }

    #[tokio::test]
    async fn agent_turn_streamed_preserves_admitted_native_tool_history_across_turns() {
        assert_admitted_native_tool_history_across_turns(true).await;
    }

    async fn assert_admitted_native_tool_history_across_turns(streaming: bool) {
        use zeroclaw_config::scattered_types::CloudEscalationPolicy;

        let requests: RoundRequests = Arc::new(Mutex::new(Vec::new()));
        let cloud_requests: CapturedToolProtocolRequests = Arc::new(Mutex::new(Vec::new()));
        let reliable = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "custom.local",
            vec![
                (
                    "custom.local".into(),
                    Box::new(RoundPolicyProvider {
                        responses: Mutex::new(vec![
                            round_response("", &["local-call"], 10),
                            round_response("first turn done", &[], 20),
                            round_response("second turn done", &[], 30),
                        ]),
                        requests: Arc::clone(&requests),
                        streaming,
                        capable: true,
                        fail_stream_after_calls: false,
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "custom.cloud".into(),
                    Box::new(HookProtocolCaptureProvider {
                        supports_native: false,
                        requests: Arc::clone(&cloud_requests),
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            0,
        );
        let mut agent = effort_routing_test_agent_with_provider(
            CloudEscalationPolicy::Never,
            effort_routing_test_routes(),
            Box::new(reliable),
            vec![Box::new(MockTool)],
        );

        for (message, expected) in [
            ("use echo", "first turn done"),
            ("what was the result?", "second turn done"),
        ] {
            let response = if streaming {
                let (event_tx, _event_rx) = tokio::sync::mpsc::channel(128);
                agent
                    .turn_streamed(message, event_tx, None)
                    .await
                    .unwrap()
                    .0
            } else {
                agent.turn(message).await.unwrap()
            };
            assert_eq!(response, expected);
        }

        assert!(
            cloud_requests.lock().is_empty(),
            "the excluded non-native cloud fallback must receive no requests"
        );
        let requests = requests.lock();
        assert_eq!(requests.len(), 3, "two turns must include one tool round");
        let second_turn = &requests[2].1;
        let call = second_turn
            .iter()
            .filter(|message| message.role == "assistant")
            .filter_map(|message| serde_json::from_str::<serde_json::Value>(&message.content).ok())
            .find(|message| message["tool_calls"][0]["id"] == "local-call")
            .expect("the next turn must retain the structured assistant tool call");
        let result = second_turn
            .iter()
            .find(|message| message.role == "tool")
            .expect("the next turn must retain the structured tool result");
        let result: serde_json::Value = serde_json::from_str(&result.content).unwrap();
        assert_eq!(result["tool_call_id"], call["tool_calls"][0]["id"]);
        assert_eq!(result["content"], "tool-out");
    }

    #[tokio::test]
    async fn agent_effort_routing_missing_hint_fails_before_provider_dispatch() {
        use zeroclaw_config::scattered_types::CloudEscalationPolicy;

        let routes = vec![zeroclaw_config::schema::ModelRouteConfig {
            hint: "local".into(),
            model_provider: "custom.local".into(),
            model: "local-model".into(),
            api_key: None,
        }];
        let (mut agent, observations) =
            effort_routing_test_agent(CloudEscalationPolicy::Auto, routes);

        let error = agent
            .turn("hi")
            .await
            .expect_err("a missing cloud hint must fail closed");
        assert!(
            error
                .to_string()
                .contains("local/cloud hints are missing or ambiguous")
        );
        assert!(observations.lock().is_empty());
    }

    #[tokio::test]
    async fn classified_route_keeps_selector_for_tool_protocol_and_unchanged_hook() {
        let default_requests: CapturedToolProtocolRequests = Arc::new(Mutex::new(Vec::new()));
        let text_requests: CapturedToolProtocolRequests = Arc::new(Mutex::new(Vec::new()));
        let router = zeroclaw_providers::router::RouterModelProvider::new(
            "classifier-router",
            vec![
                (
                    "default".into(),
                    Box::new(HookProtocolCaptureProvider {
                        supports_native: true,
                        requests: Arc::clone(&default_requests),
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "text".into(),
                    Box::new(HookProtocolCaptureProvider {
                        supports_native: false,
                        requests: Arc::clone(&text_requests),
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            vec![(
                "text".into(),
                zeroclaw_providers::router::Route {
                    provider_name: "text".into(),
                    model: "text-model".into(),
                },
            )],
            "native-model".into(),
        );
        let route_resolver = Arc::new(zeroclaw_providers::router::ModelRouteResolver::new(
            vec![(
                "text".into(),
                zeroclaw_providers::router::Route {
                    provider_name: "text".into(),
                    model: "text-model".into(),
                },
            )],
            "default".into(),
            "native-model".into(),
        ));
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let workspace = tempfile::tempdir().expect("temp workspace");
        let memory: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, workspace.path(), None)
                .expect("memory creation should succeed"),
        );
        let mut hooks = crate::hooks::HookRunner::new();
        hooks.register(Box::new(UnchangedBeforeLlmHook));
        let mut agent = Agent::builder()
            .model_provider(Box::new(router))
            .model_provider_name("classifier-router".into())
            .model_name("native-model".into())
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(memory)
            .observer(Arc::from(crate::observability::NoopObserver {}))
            .classification_config(zeroclaw_config::schema::QueryClassificationConfig {
                enabled: true,
                rules: vec![zeroclaw_config::schema::ClassificationRule {
                    hint: "text".into(),
                    keywords: vec!["quick".into()],
                    patterns: vec![],
                    min_length: None,
                    max_length: None,
                    priority: 10,
                }],
            })
            .model_route_resolver(route_resolver)
            .hook_runner(Some(Arc::new(hooks)))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(workspace.path().to_path_buf())
            .build()
            .expect("agent should build");

        assert_eq!(
            agent.turn("quick routed request").await.unwrap(),
            "routed response"
        );
        assert!(
            default_requests.lock().is_empty(),
            "an unchanged hook must not replace the classifier's route selector"
        );
        let requests = text_requests.lock();
        assert_eq!(
            requests.len(),
            1,
            "the classified route must receive the request"
        );
        let (model, sent_native_tools, messages) = &requests[0];
        assert_eq!(model, "text-model");
        assert!(
            !sent_native_tools,
            "tool capability must come from the routed text provider"
        );
        let system_prompt = messages
            .iter()
            .find(|message| message.role == "system")
            .expect("provider request must include a system prompt")
            .content
            .as_str();
        assert!(system_prompt.contains("## Tools"));
        assert!(system_prompt.contains("## Tool Use Protocol"));
        assert!(system_prompt.contains("<tool_call>"));
    }

    #[tokio::test]
    async fn from_config_passes_extra_headers_to_custom_provider() {
        use axum::{Json, Router, http::HeaderMap, routing::post};
        use tempfile::TempDir;
        use tokio::net::TcpListener;

        let captured_headers: Arc<std::sync::Mutex<Option<HashMap<String, String>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let captured_headers_clone = captured_headers.clone();

        let app = Router::new().route(
            "/chat/completions",
            post(
                move |headers: HeaderMap, Json(_body): Json<serde_json::Value>| {
                    let captured_headers = captured_headers_clone.clone();
                    async move {
                        let collected = headers
                            .iter()
                            .filter_map(|(name, value)| {
                                value
                                    .to_str()
                                    .ok()
                                    .map(|value| (name.as_str().to_string(), value.to_string()))
                            })
                            .collect();
                        *captured_headers.lock().unwrap() = Some(collected);
                        Json(serde_json::json!({
                            "choices": [{
                                "message": {
                                    "content": "hello from mock"
                                }
                            }]
                        }))
                    }
                },
            ),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = listener.local_addr().unwrap();
        let server_handle = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp = TempDir::new().expect("temp dir");
        let workspace_dir = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace_dir).unwrap();

        let mut config = zeroclaw_config::schema::Config {
            data_dir: workspace_dir,
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        {
            let entry = config
                .providers
                .models
                .ensure("custom", "default")
                .expect("custom model_provider type slot");
            entry.api_key = Some("test-key".to_string());
            entry.model = Some("test-model".to_string());
            entry.uri = Some(format!("http://{mock_addr}"));
            entry.extra_headers.insert(
                "User-Agent".to_string(),
                "zeroclaw-web-test/1.0".to_string(),
            );
            entry
                .extra_headers
                .insert("X-Title".to_string(), "zeroclaw-web".to_string());
        }
        config.memory.backend = "none".to_string();
        config.memory.auto_save = false;

        // An explicit agent is required. Wire up a minimal agent that
        // points at the synthesized model_provider entry, then construct
        // Agent::from_config against it.
        config.risk_profiles.insert(
            "test-profile".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let agent_cfg = zeroclaw_config::schema::AliasedAgentConfig {
            model_provider: "custom.default".into(),
            risk_profile: "test-profile".into(),
            ..zeroclaw_config::schema::AliasedAgentConfig::default()
        };
        config.agents.insert("test-agent".to_string(), agent_cfg);

        let mut agent = Agent::from_config(&config, "test-agent")
            .await
            .expect("agent from config");
        let response = agent.turn("hello").await.expect("agent turn");

        assert_eq!(response, "hello from mock");

        let headers = captured_headers
            .lock()
            .unwrap()
            .clone()
            .expect("captured headers");
        assert_eq!(
            headers.get("user-agent").map(String::as_str),
            Some("zeroclaw-web-test/1.0")
        );
        assert_eq!(
            headers.get("x-title").map(String::as_str),
            Some("zeroclaw-web")
        );

        server_handle.abort();
    }

    #[tokio::test]
    async fn from_config_accepts_openai_alias_with_requires_openai_auth() {
        use tempfile::TempDir;
        use zeroclaw_config::schema::{
            AliasedAgentConfig, Config, ModelProviderConfig, OpenAIModelProviderConfig,
            RiskProfileConfig, WireApi,
        };

        let tmp = TempDir::new().expect("temp dir");
        let workspace_dir = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace_dir).expect("workspace dir");

        let mut config = Config {
            data_dir: workspace_dir,
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        config.memory.backend = "none".to_string();
        config.memory.auto_save = false;
        config
            .risk_profiles
            .insert("test-profile".to_string(), RiskProfileConfig::default());
        config.providers.models.openai.insert(
            "codex".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-5.4".to_string()),
                    requires_openai_auth: true,
                    wire_api: Some(WireApi::Responses),
                    ..ModelProviderConfig::default()
                },
            },
        );
        config.agents.insert(
            "test-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "openai.codex".into(),
                risk_profile: "test-profile".into(),
                ..AliasedAgentConfig::default()
            },
        );

        let result = Agent::from_config(&config, "test-agent").await;

        assert!(
            result.is_ok(),
            "openai alias with requires_openai_auth should construct via Codex OAuth path: {}",
            result.err().unwrap()
        );
    }

    #[tokio::test]
    async fn acp_agent_session_tools_receive_the_owned_store_view() {
        use tempfile::TempDir;
        use zeroclaw_config::schema::{
            AliasedAgentConfig, Config, ModelProviderConfig, OpenAIModelProviderConfig,
            RiskProfileConfig,
        };
        use zeroclaw_infra::acp_session_store::AcpSessionStore;

        let tmp = TempDir::new().expect("temp dir");
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&data_dir).expect("data dir");
        let mut config = Config {
            data_dir: data_dir.clone(),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        config.tools.optional = vec![
            "delegate".into(),
            "sessions_list".into(),
            "sessions_history".into(),
            "sessions_current".into(),
            "sessions_send".into(),
        ];
        config.memory.backend = "none".to_string();
        config.memory.auto_save = false;
        config
            .risk_profiles
            .insert("test-profile".to_string(), RiskProfileConfig::default());
        config.providers.models.openai.insert(
            "default".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o-mini".to_string()),
                    api_key: Some("test-key".to_string()),
                    ..Default::default()
                },
            },
        );
        config.agents.insert(
            "test-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "openai.default".into(),
                risk_profile: "test-profile".into(),
                ..Default::default()
            },
        );

        let store = Arc::new(AcpSessionStore::new(tmp.path()).expect("ACP store"));
        let current = "11111111-1111-4111-8111-111111111111";
        let previous = "22222222-2222-4222-8222-222222222222";
        store
            .create_session(current, "test-agent", "/current", None)
            .unwrap();
        store
            .create_session(previous, "test-agent", "/previous", None)
            .unwrap();
        store
            .append_turn(
                previous,
                &[ConversationMessage::Chat(ChatMessage::assistant(
                    "durable previous answer",
                ))],
            )
            .unwrap();

        let agent = Agent::from_config_with_session_cwd_and_mcp_backchannel_and_acp_sessions(
            &config,
            "test-agent",
            Some(&data_dir),
            false,
            true,
            true,
            None,
            None,
            None,
            Arc::clone(&store),
        )
        .await
        .expect("ACP agent construction");

        let authority = crate::live_config_authority::LiveConfigAuthority::new(config);
        let managed = Agent::from_live_config_with_session_cwd_and_mcp_backchannel_and_acp_sessions_with_capability(
            authority.live_handle(),
            "test-agent",
            Some(&data_dir),
            false,
            true,
            true,
            None,
            None,
            None,
            Arc::clone(&store),
            Some(authority.execution_capability()),
        )
        .await
        .expect("managed ACP agent construction");

        for agent in [&agent, &managed] {
            zeroclaw_api::TOOL_LOOP_SESSION_KEY
                .scope(Some(current.to_string()), async {
                    let listed = agent
                        .execute_tool_for_test("sessions_list", serde_json::json!({}))
                        .await
                        .expect("sessions_list registered")
                        .unwrap();
                    assert!(listed.success);
                    assert!(listed.output.contains(current));
                    assert!(listed.output.contains(previous));

                    let history = agent
                        .execute_tool_for_test(
                            "sessions_history",
                            serde_json::json!({"session_id": previous}),
                        )
                        .await
                        .expect("sessions_history registered")
                        .unwrap();
                    assert!(history.success);
                    assert!(history.output.contains("durable previous answer"));
                })
                .await;
        }

        let _deletion = authority
            .agent_lifecycle()
            .begin_delete("test-agent")
            .unwrap();
        let error = managed
            .delegate_tool
            .as_ref()
            .expect("constructed delegate tool")
            .execute(serde_json::json!({"agent": "test-agent", "prompt": "blocked"}))
            .await
            .expect_err("constructed delegate must retain lifecycle admission");
        assert!(matches!(
            error.downcast_ref::<crate::live_config_authority::AgentExecutionError>(),
            Some(crate::live_config_authority::AgentExecutionError::Admission(
                crate::live_config_authority::AgentAdmissionError::Deleting { alias }
            )) if alias == "test-agent"
        ));
    }

    #[tokio::test]
    async fn from_config_preserves_alias_for_cost_recording() {
        use crate::agent::cost::{
            TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext,
            build_model_provider_pricing, record_tool_loop_cost_usage,
        };
        use crate::cost::CostTracker;
        use tempfile::TempDir;
        use zeroclaw_config::schema::{
            AliasedAgentConfig, Config, ModelProviderConfig, OpenAIModelProviderConfig,
            RiskProfileConfig,
        };

        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        config.memory.backend = "none".to_string();
        config.memory.auto_save = false;
        config.cost.enabled = true;
        config
            .risk_profiles
            .insert("test-profile".to_string(), RiskProfileConfig::default());
        config.providers.models.openai.insert(
            "fast".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o-mini".to_string()),
                    api_key: Some("test-key".to_string()),
                    pricing: HashMap::from([
                        ("gpt-4o-mini.input".to_string(), 0.15),
                        ("gpt-4o-mini.output".to_string(), 0.60),
                    ]),
                    ..Default::default()
                },
            },
        );
        config.providers.models.openai.insert(
            "smart".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    api_key: Some("test-key".to_string()),
                    pricing: HashMap::from([
                        ("gpt-4o.input".to_string(), 2.50),
                        ("gpt-4o.output".to_string(), 10.00),
                    ]),
                    ..Default::default()
                },
            },
        );
        config.agents.insert(
            "test-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "openai.fast".into(),
                risk_profile: "test-profile".into(),
                ..Default::default()
            },
        );

        let agent = Agent::from_config(&config, "test-agent").await.unwrap();
        assert_eq!(agent.model_provider_name, "openai.fast");

        let tracker = Arc::new(CostTracker::new(config.cost.clone(), &config.data_dir).unwrap());
        let context = ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(build_model_provider_pricing(&config)),
        );
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(1_000_000),
            cached_input_tokens: Some(0),
            cache_creation_input_tokens: None,
        };

        let (_, cost_usd) = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(context), async {
                record_tool_loop_cost_usage(&agent.model_provider_name, &agent.model_name, &usage)
            })
            .await
            .unwrap();

        assert!(
            (cost_usd - 0.75).abs() < 1e-12,
            "selected alias must charge its own rates, not the sibling's $12.50"
        );
        let summary = tracker.get_summary().unwrap();
        assert!((summary.daily_cost_usd - 0.75).abs() < 1e-12);
    }

    #[test]
    fn builder_allowed_tools_none_keeps_all_tools() {
        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![]),
        });

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .allowed_tools(None)
            .build()
            .expect("agent builder should succeed with valid config");

        assert_eq!(agent.tools.len(), 1);
        assert_eq!(agent.tools[0].name(), "echo");
    }

    #[test]
    fn builder_allowed_tools_some_filters_tools() {
        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![]),
        });

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .allowed_tools(Some(vec!["nonexistent".to_string()]))
            .build()
            .expect("agent builder should succeed with valid config");

        assert!(
            agent.tools.is_empty(),
            "No tools should match a non-existent allowlist entry"
        );
    }

    #[test]
    fn session_cwd_keeps_workspace_in_allowed_roots() {
        let tmp = tempfile::TempDir::new().unwrap();
        let workspace = tmp.path().join("workspace");
        let session = tmp.path().join("session");
        let _ = std::fs::create_dir_all(&workspace);
        let _ = std::fs::create_dir_all(&session);

        let skill_file = workspace.join("SKILL.md");
        let _ = std::fs::write(&skill_file, "body");
        // is_resolved_path_allowed expects a canonicalized path (symlinks resolved).
        let skill_resolved = std::fs::canonicalize(&skill_file).unwrap_or(skill_file);

        let risk_profile = zeroclaw_config::schema::RiskProfileConfig::default();

        // Policy WITH the fix: workspace pushed into allowed_roots.
        let mut policy = SecurityPolicy::from_risk_profile(&risk_profile, &session);
        policy.allowed_roots.push(workspace.clone());
        assert!(
            policy.is_resolved_path_allowed(&skill_resolved),
            "workspace skills must remain readable when session_cwd differs"
        );

        // Without the push the same path must be denied, confirming the push
        // is the load-bearing fix rather than an incidental side-effect.
        let policy_no_push = SecurityPolicy::from_risk_profile(&risk_profile, &session);
        assert!(
            !policy_no_push.is_resolved_path_allowed(&skill_resolved),
            "without allowed_roots.push, workspace files must be outside the sandbox"
        );
    }

    #[test]
    fn seed_history_prepends_system_and_skips_system_from_seed() {
        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![]),
        });

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let seed = vec![
            ChatMessage::system("old system prompt"),
            ChatMessage::user("hello"),
            ChatMessage::assistant("hi there"),
        ];
        agent.seed_history(&seed);

        let history = agent.history();
        // First message should be a freshly built system prompt (not the seed one)
        assert!(matches!(&history[0], ConversationMessage::Chat(m) if m.role == "system"));
        // System message from seed should be skipped, so next is user
        assert!(
            matches!(&history[1], ConversationMessage::Chat(m) if m.role == "user" && m.content == "hello")
        );
        assert!(
            matches!(&history[2], ConversationMessage::Chat(m) if m.role == "assistant" && m.content == "hi there")
        );
        assert_eq!(history.len(), 3);
    }

    #[test]
    fn set_tool_dispatcher_refreshes_existing_system_prompt() {
        use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage};

        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![]),
        });
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(XmlToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        agent.seed_history(&[ChatMessage::user("hello")]);
        let before = match agent.history().first() {
            Some(ConversationMessage::Chat(m)) if m.role == "system" => m.content.clone(),
            other => panic!("expected a system prompt first, got {other:?}"),
        };
        assert!(
            before.contains("Tool Use Protocol"),
            "xml dispatcher system prompt should carry the xml tool protocol"
        );

        agent.set_tool_dispatcher(Box::new(NativeToolDispatcher));
        let after = match agent.history().first() {
            Some(ConversationMessage::Chat(m)) if m.role == "system" => m.content.clone(),
            other => panic!("expected a system prompt first, got {other:?}"),
        };
        assert!(
            !after.contains("Tool Use Protocol"),
            "native dispatcher system prompt must not carry the xml tool protocol after swap"
        );
    }

    #[test]
    fn seed_conversation_history_preserves_tool_call_variants() {
        use zeroclaw_api::model_provider::{
            ChatMessage, ConversationMessage, ToolCall, ToolResultMessage,
        };

        let provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![]),
        });

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let messages = vec![
            ConversationMessage::Chat(ChatMessage::user("run it")),
            ConversationMessage::AssistantToolCalls {
                text: None,
                tool_calls: vec![ToolCall {
                    id: "tc-1".into(),
                    name: "shell".into(),
                    arguments: r#"{"command":"ls"}"#.into(),
                    extra_content: None,
                }],
                reasoning_content: None,
            },
            ConversationMessage::ToolResults(vec![ToolResultMessage {
                tool_call_id: "tc-1".into(),
                content: "ok".into(),
                tool_name: String::new(),
            }]),
            ConversationMessage::Chat(ChatMessage::assistant("done")),
        ];

        agent.seed_conversation_history(messages);

        // System prompt may have been prepended; find non-system messages
        let non_system: Vec<_> = agent
            .history()
            .iter()
            .filter(|m| !matches!(m, ConversationMessage::Chat(c) if c.role == "system"))
            .collect();

        assert_eq!(non_system.len(), 4);
        assert!(
            matches!(non_system[1], ConversationMessage::AssistantToolCalls { tool_calls, .. } if tool_calls[0].id == "tc-1")
        );
        assert!(
            matches!(non_system[2], ConversationMessage::ToolResults(r) if r[0].tool_call_id == "tc-1")
        );
    }

    #[test]
    fn seed_history_trims_over_cap_restore_and_returns_transport_event() {
        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut agent = trim_history_test_agent(1, observer);

        let event = agent.seed_history_with_event(&[
            ChatMessage::user("old request"),
            ChatMessage::assistant("old answer"),
            ChatMessage::user("new request"),
            ChatMessage::assistant("new answer"),
        ]);

        assert!(matches!(
            event,
            Some(TurnEvent::HistoryTrimmed {
                dropped_messages: 2,
                kept_turns: 1,
                ..
            })
        ));
        assert!(agent.history_has_trim_breadcrumb);
        assert!(matches!(
            agent.history.get(2),
            Some(ConversationMessage::Chat(message))
                if message.role == "user" && message.content == "new request"
        ));
        assert_eq!(
            capturing
                .events
                .lock()
                .iter()
                .filter(|event| matches!(event, ObserverEvent::HistoryTrimmed { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn seed_conversation_history_trims_over_cap_restore_without_splitting_tools() {
        use zeroclaw_providers::{ToolCall, ToolResultMessage};

        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut agent = trim_history_test_agent(1, observer);
        let event = agent.seed_conversation_history_with_event(vec![
            ConversationMessage::Chat(ChatMessage::user("old request")),
            ConversationMessage::Chat(ChatMessage::assistant("old answer")),
            ConversationMessage::Chat(ChatMessage::user("new request")),
            ConversationMessage::AssistantToolCalls {
                text: Some("running".into()),
                tool_calls: vec![ToolCall {
                    id: "seed-call".into(),
                    name: "echo".into(),
                    arguments: "{}".into(),
                    extra_content: None,
                }],
                reasoning_content: None,
            },
            ConversationMessage::ToolResults(vec![ToolResultMessage {
                tool_call_id: "seed-call".into(),
                content: "result".into(),
                tool_name: "echo".into(),
            }]),
            ConversationMessage::Chat(ChatMessage::assistant("new answer")),
        ]);

        assert!(matches!(
            event,
            Some(TurnEvent::HistoryTrimmed {
                dropped_messages: 2,
                kept_turns: 1,
                ..
            })
        ));
        assert!(matches!(
            (&agent.history[3], &agent.history[4]),
            (
                ConversationMessage::AssistantToolCalls { tool_calls, .. },
                ConversationMessage::ToolResults(results),
            ) if tool_calls[0].id == "seed-call" && results[0].tool_call_id == "seed-call"
        ));
        assert_eq!(
            capturing
                .events
                .lock()
                .iter()
                .filter(|event| matches!(event, ObserverEvent::HistoryTrimmed { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn clear_history_resets_trim_breadcrumb_provenance_before_reuse() {
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = trim_history_test_agent(1, observer);
        agent.history = vec![
            ConversationMessage::Chat(ChatMessage::system("system")),
            ConversationMessage::Chat(ChatMessage::user("old user")),
            ConversationMessage::Chat(ChatMessage::assistant("old assistant")),
            ConversationMessage::Chat(ChatMessage::user("new user")),
            ConversationMessage::Chat(ChatMessage::assistant("new assistant")),
        ];
        let _ = agent.trim_history(None);
        assert!(agent.history_has_trim_breadcrumb);

        agent.clear_history();
        assert!(!agent.history_has_trim_breadcrumb);

        let breadcrumb = crate::i18n::get_required_cli_string("history-trim-breadcrumb");
        agent.seed_history(&[
            ChatMessage::user(breadcrumb.clone()),
            ChatMessage::assistant("user-authored marker reply"),
        ]);
        assert!(!agent.history_has_trim_breadcrumb);

        agent.seed_history(&[
            ChatMessage::user("later user"),
            ChatMessage::assistant("later assistant"),
        ]);
        assert!(agent.history_has_trim_breadcrumb);
        assert_eq!(
            agent
                .history
                .iter()
                .filter(|message| matches!(
                    message,
                    ConversationMessage::Chat(chat) if chat.content == breadcrumb
                ))
                .count(),
            1,
            "the user-authored marker must be dropped as an ordinary old turn before one synthetic breadcrumb is inserted"
        );
        assert!(agent.history.iter().any(|message| matches!(
            message,
            ConversationMessage::Chat(chat)
                if chat.role == "user" && chat.content == "later user"
        )));
    }

    #[test]
    fn append_seed_history_preserves_existing_trim_breadcrumb_provenance() {
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = trim_history_test_agent(1, observer);
        agent.seed_history(&[
            ChatMessage::user("old user"),
            ChatMessage::assistant("old assistant"),
            ChatMessage::user("kept user"),
            ChatMessage::assistant("kept assistant"),
        ]);
        assert!(agent.history_has_trim_breadcrumb);

        agent.seed_history(&[
            ChatMessage::user("appended user"),
            ChatMessage::assistant("appended assistant"),
        ]);

        let breadcrumb = crate::i18n::get_required_cli_string("history-trim-breadcrumb");
        assert!(agent.history_has_trim_breadcrumb);
        assert_eq!(
            agent
                .history
                .iter()
                .filter(|message| matches!(
                    message,
                    ConversationMessage::Chat(chat) if chat.content == breadcrumb
                ))
                .count(),
            1
        );
        assert!(agent.history.iter().any(|message| matches!(
            message,
            ConversationMessage::Chat(chat)
                if chat.role == "user" && chat.content == "appended user"
        )));
    }

    #[test]
    fn append_conversation_seed_preserves_existing_trim_breadcrumb_provenance() {
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = trim_history_test_agent(1, observer);
        agent.seed_conversation_history(vec![
            ConversationMessage::Chat(ChatMessage::user("old user")),
            ConversationMessage::Chat(ChatMessage::assistant("old assistant")),
            ConversationMessage::Chat(ChatMessage::user("kept user")),
            ConversationMessage::Chat(ChatMessage::assistant("kept assistant")),
        ]);
        assert!(agent.history_has_trim_breadcrumb);

        agent.seed_conversation_history(vec![
            ConversationMessage::Chat(ChatMessage::user("appended user")),
            ConversationMessage::Chat(ChatMessage::assistant("appended assistant")),
        ]);

        let breadcrumb = crate::i18n::get_required_cli_string("history-trim-breadcrumb");
        assert!(agent.history_has_trim_breadcrumb);
        assert_eq!(
            agent
                .history
                .iter()
                .filter(|message| matches!(
                    message,
                    ConversationMessage::Chat(chat) if chat.content == breadcrumb
                ))
                .count(),
            1
        );
        assert!(agent.history.iter().any(|message| matches!(
            message,
            ConversationMessage::Chat(chat)
                if chat.role == "user" && chat.content == "appended user"
        )));
    }

    /// Mock provider that captures whether tool specs were passed to `stream_chat`
    /// and returns a tool call followed by a text response through the stream.
    struct StreamToolCaptureModelProvider {
        tools_received: Arc<Mutex<Vec<bool>>>,
        call_count: Arc<Mutex<usize>>,
    }

    #[async_trait]
    impl ModelProvider for StreamToolCaptureModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("ok".into())
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            self.tools_received.lock().push(request.tools.is_some());
            let mut count = self.call_count.lock();
            *count += 1;
            if *count == 1 {
                Ok(zeroclaw_providers::ChatResponse {
                    text: Some(String::new()),
                    tool_calls: vec![zeroclaw_providers::ToolCall {
                        id: "00000000-0000-0000-0000-000000000001".into(),
                        name: "echo".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                    usage: None,
                    reasoning_content: None,
                })
            } else {
                Ok(zeroclaw_providers::ChatResponse {
                    text: Some("stream-done".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                })
            }
        }

        fn supports_native_tools(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: zeroclaw_providers::traits::StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_providers::traits::StreamResult<zeroclaw_providers::traits::StreamEvent>,
        > {
            use futures_util::stream::{self, StreamExt};
            self.tools_received.lock().push(request.tools.is_some());
            let mut count = self.call_count.lock();
            *count += 1;
            if *count == 1 {
                let tc = zeroclaw_providers::traits::StreamEvent::ToolCall(
                    zeroclaw_providers::ToolCall {
                        id: "00000000-0000-0000-0000-000000000001".into(),
                        name: "echo".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    },
                );
                stream::iter(vec![
                    Ok(tc),
                    Ok(zeroclaw_providers::traits::StreamEvent::Final),
                ])
                .boxed()
            } else {
                let chunk = zeroclaw_providers::traits::StreamEvent::TextDelta(
                    zeroclaw_providers::traits::StreamChunk {
                        delta: "stream-done".into(),
                        is_final: false,
                        reasoning: None,
                        token_count: 0,
                    },
                );
                stream::iter(vec![
                    Ok(chunk),
                    Ok(zeroclaw_providers::traits::StreamEvent::Final),
                ])
                .boxed()
            }
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for StreamToolCaptureModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "StreamToolCaptureModelProvider"
        }
    }

    #[tokio::test]
    async fn turn_streamed_passes_tool_specs_to_provider() {
        let tools_received = Arc::new(Mutex::new(Vec::new()));
        let model_provider = Box::new(StreamToolCaptureModelProvider {
            tools_received: tools_received.clone(),
            call_count: Arc::new(Mutex::new(0)),
        });

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let (response, _) = agent
            .turn_streamed("use the echo tool", event_tx, None)
            .await
            .unwrap();
        assert_eq!(response, "stream-done");

        // Verify tools were passed in both stream_chat calls
        let received = tools_received.lock();
        assert!(
            received.len() >= 2,
            "Expected at least 2 stream_chat calls, got {}",
            received.len()
        );
        assert!(
            received[0],
            "First stream_chat call should have received tool specs"
        );
        assert!(
            received[1],
            "Second stream_chat call should have received tool specs"
        );

        // Collect events and verify tool call + tool result were emitted
        let mut events = Vec::new();
        while let Ok(ev) = event_rx.try_recv() {
            events.push(ev);
        }
        let has_tool_call = events
            .iter()
            .any(|e| matches!(e, TurnEvent::ToolCall { name, .. } if name == "echo"));
        let has_tool_result = events
            .iter()
            .any(|e| matches!(e, TurnEvent::ToolResult { name, .. } if name == "echo"));
        assert!(
            has_tool_call,
            "Should have emitted a ToolCall event for 'echo'"
        );
        assert!(
            has_tool_result,
            "Should have emitted a ToolResult event for 'echo'"
        );

        // Verify ID correlation
        let call_id = events
            .iter()
            .find_map(|e| {
                if let TurnEvent::ToolCall { id, .. } = e {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .expect("ToolCall should have an ID");

        let result_id = events
            .iter()
            .find_map(|e| {
                if let TurnEvent::ToolResult { id, .. } = e {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .expect("ToolResult should have an ID");

        assert_eq!(
            call_id, result_id,
            "ToolCall and ToolResult should share the same ID for correlation"
        );

        // Verify it's a valid UUID
        assert!(
            uuid::Uuid::parse_str(&call_id).is_ok(),
            "Generated ID should be a valid UUID: got '{}'",
            call_id
        );
    }

    fn tool_receipts_enabled_config(enabled: bool) -> zeroclaw_config::schema::AliasedAgentConfig {
        zeroclaw_config::schema::AliasedAgentConfig {
            resolved: zeroclaw_config::schema::ResolvedRuntime {
                tool_receipts: zeroclaw_config::schema::ToolReceiptsConfig {
                    enabled,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..zeroclaw_config::schema::AliasedAgentConfig::default()
        }
    }

    fn streamed_agent_with_receipts(enabled: bool) -> Agent {
        let model_provider = Box::new(StreamToolCaptureModelProvider {
            tools_received: Arc::new(Mutex::new(Vec::new())),
            call_count: Arc::new(Mutex::new(0)),
        });
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .config(tool_receipts_enabled_config(enabled))
            .build()
            .expect("agent builder should succeed with valid config")
    }

    fn history_has_receipt(agent: &Agent) -> bool {
        agent.history().iter().any(|m| match m {
            ConversationMessage::ToolResults(results) => results
                .iter()
                .any(|r| r.content.contains("[receipt: zc-receipt-")),
            _ => false,
        })
    }

    // RED on upstream/master: the streamed turn path (ACP, gateway WS) hardcoded
    // `receipt_generator: None`, so an enabled config produced zero receipts.
    // GREEN once `turn_streamed` derives the scope from its own config through
    // the shared `ReceiptScope::from_config` seam.
    #[tokio::test]
    async fn turn_streamed_signs_tool_results_when_receipts_enabled() {
        let mut agent = streamed_agent_with_receipts(true);
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        agent
            .turn_streamed("use the echo tool", event_tx, None)
            .await
            .expect("streamed turn should succeed");
        assert!(
            history_has_receipt(&agent),
            "enabled receipts must sign tool results on the streamed path"
        );
    }

    // GREEN control: disabled config produces no receipts on the same path.
    #[tokio::test]
    async fn turn_streamed_omits_receipts_when_disabled() {
        let mut agent = streamed_agent_with_receipts(false);
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        agent
            .turn_streamed("use the echo tool", event_tx, None)
            .await
            .expect("streamed turn should succeed");
        assert!(
            !history_has_receipt(&agent),
            "disabled receipts must not sign tool results"
        );
    }

    fn show_in_response_config(show: bool) -> zeroclaw_config::schema::AliasedAgentConfig {
        zeroclaw_config::schema::AliasedAgentConfig {
            resolved: zeroclaw_config::schema::ResolvedRuntime {
                tool_receipts: zeroclaw_config::schema::ToolReceiptsConfig {
                    enabled: true,
                    show_in_response: show,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..zeroclaw_config::schema::AliasedAgentConfig::default()
        }
    }

    fn streamed_agent_with_config(config: zeroclaw_config::schema::AliasedAgentConfig) -> Agent {
        let model_provider = Box::new(StreamToolCaptureModelProvider {
            tools_received: Arc::new(Mutex::new(Vec::new())),
            call_count: Arc::new(Mutex::new(0)),
        });
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .config(config)
            .build()
            .expect("agent builder should succeed with valid config")
    }

    // RED on the pre-fix branch: `show_in_response` was read only in the channel
    // orchestrator, so ACP/WS/CLI turns never appended the auditable block.
    // GREEN once the turn paths route the collector through
    // `append_receipts_block`.
    #[tokio::test]
    async fn turn_streamed_appends_receipts_block_when_show_in_response() {
        let mut agent = streamed_agent_with_config(show_in_response_config(true));
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let (response, _msgs) = agent
            .turn_streamed("use the echo tool", event_tx, None)
            .await
            .expect("streamed turn should succeed");
        assert!(
            response.contains("---\nTool receipts:") && response.contains("zc-receipt-"),
            "show_in_response must append the Tool receipts block to the reply, got: {response}"
        );
    }

    // Control: with show_in_response off the reply carries no receipts block,
    // even though receipts are still signed into history.
    #[tokio::test]
    async fn turn_streamed_omits_receipts_block_when_show_in_response_off() {
        let mut agent = streamed_agent_with_config(show_in_response_config(false));
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let (response, _msgs) = agent
            .turn_streamed("use the echo tool", event_tx, None)
            .await
            .expect("streamed turn should succeed");
        assert!(
            !response.contains("Tool receipts:"),
            "no receipts block when show_in_response is off, got: {response}"
        );
        assert!(
            history_has_receipt(&agent),
            "receipts are still signed into history when only the reply block is off"
        );
    }

    // The receipt-echo system-prompt addendum is added on the turn path when
    // inject_system_prompt is on (default), matching the channel orchestrator.
    #[test]
    fn build_system_prompt_injects_receipt_addendum_when_enabled() {
        let agent = streamed_agent_with_config(show_in_response_config(true));
        let prompt = agent
            .build_system_prompt()
            .expect("system prompt should build");
        assert!(
            prompt.contains("## Tool Execution Receipts"),
            "enabled receipts with inject_system_prompt must add the addendum"
        );
    }

    /// then finishes. Used to verify serial dispatch ordering.
    struct TwoToolCallStreamModelProvider {
        call_count: Arc<Mutex<usize>>,
    }

    #[async_trait]
    impl ModelProvider for TwoToolCallStreamModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("ok".into())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            Ok(zeroclaw_providers::ChatResponse {
                text: Some("done".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            })
        }

        fn supports_native_tools(&self) -> bool {
            true
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn supports_streaming_tool_events(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: zeroclaw_providers::traits::StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_providers::traits::StreamResult<zeroclaw_providers::traits::StreamEvent>,
        > {
            use futures_util::stream::{self, StreamExt};
            let mut count = self.call_count.lock();
            *count += 1;
            if *count == 1 {
                stream::iter(vec![
                    Ok(zeroclaw_providers::traits::StreamEvent::ToolCall(
                        zeroclaw_providers::ToolCall {
                            id: "00000000-0000-0000-0000-000000000001".into(),
                            name: "echo".into(),
                            arguments: "{}".into(),
                            extra_content: None,
                        },
                    )),
                    Ok(zeroclaw_providers::traits::StreamEvent::ToolCall(
                        zeroclaw_providers::ToolCall {
                            id: "00000000-0000-0000-0000-000000000002".into(),
                            name: "echo".into(),
                            arguments: "{}".into(),
                            extra_content: None,
                        },
                    )),
                    Ok(zeroclaw_providers::traits::StreamEvent::Final),
                ])
                .boxed()
            } else {
                stream::iter(vec![
                    Ok(zeroclaw_providers::traits::StreamEvent::TextDelta(
                        zeroclaw_providers::traits::StreamChunk {
                            delta: "stream-done".into(),
                            is_final: false,
                            reasoning: None,
                            token_count: 0,
                        },
                    )),
                    Ok(zeroclaw_providers::traits::StreamEvent::Final),
                ])
                .boxed()
            }
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for TwoToolCallStreamModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "TwoToolCallStreamModelProvider"
        }
    }

    #[tokio::test]
    async fn turn_streamed_dispatches_multiple_tools_serially_when_parallel_disabled() {
        let model_provider = Box::new(TwoToolCallStreamModelProvider {
            call_count: Arc::new(Mutex::new(0)),
        });

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        // Default resolved config has parallel_tools = false; this is the
        // serial path under test.
        assert!(
            !agent.config.resolved.parallel_tools,
            "test precondition: parallel_tools must be disabled"
        );

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let (response, _) = agent
            .turn_streamed("use echo twice", event_tx, None)
            .await
            .unwrap();
        assert_eq!(response, "stream-done");

        // Reduce events to the call/result sequence, tagged by id.
        let mut seq: Vec<(&'static str, String)> = Vec::new();
        while let Ok(ev) = event_rx.try_recv() {
            match ev {
                TurnEvent::ToolCall { id, .. } => seq.push(("call", id)),
                TurnEvent::ToolResult { id, .. } => seq.push(("result", id)),
                _ => {}
            }
        }

        let id1 = "00000000-0000-0000-0000-000000000001";
        let id2 = "00000000-0000-0000-0000-000000000002";
        assert_eq!(
            seq,
            vec![
                ("call", id1.to_string()),
                ("result", id1.to_string()),
                ("call", id2.to_string()),
                ("result", id2.to_string()),
            ],
            "serial dispatch must interleave call->result per tool, not batch all \
             starts then all results; got {seq:?}"
        );
    }

    struct PreExecutedToolModelProvider;

    #[async_trait]
    impl ModelProvider for PreExecutedToolModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok(String::new())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            Ok(zeroclaw_providers::ChatResponse {
                text: Some(String::new()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            })
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: zeroclaw_providers::traits::StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_providers::traits::StreamResult<zeroclaw_providers::traits::StreamEvent>,
        > {
            use futures_util::stream::{self, StreamExt};

            stream::iter(vec![
                Ok(
                    zeroclaw_providers::traits::StreamEvent::PreExecutedToolCall {
                        name: "file_read".into(),
                        args: "{\"path\":\"a.txt\"}".into(),
                    },
                ),
                Ok(
                    zeroclaw_providers::traits::StreamEvent::PreExecutedToolCall {
                        name: "shell".into(),
                        args: "{\"command\":\"pwd\"}".into(),
                    },
                ),
                Ok(
                    zeroclaw_providers::traits::StreamEvent::PreExecutedToolResult {
                        name: "file_read".into(),
                        output: "a".into(),
                    },
                ),
                Ok(
                    zeroclaw_providers::traits::StreamEvent::PreExecutedToolResult {
                        name: "shell".into(),
                        output: "b".into(),
                    },
                ),
                Ok(zeroclaw_providers::traits::StreamEvent::TextDelta(
                    zeroclaw_providers::traits::StreamChunk::delta("done"),
                )),
                Ok(zeroclaw_providers::traits::StreamEvent::Final),
            ])
            .boxed()
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for PreExecutedToolModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "PreExecutedToolModelProvider"
        }
    }

    #[tokio::test]
    async fn pre_executed_tool_results_keep_ids_when_calls_overlap() {
        let model_provider = Box::new(PreExecutedToolModelProvider);

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let _ = agent
            .turn_streamed("use pre-executed tools", event_tx, None)
            .await
            .unwrap();

        let mut call_ids = HashMap::new();
        let mut result_ids = HashMap::new();
        while let Ok(event) = event_rx.try_recv() {
            match event {
                TurnEvent::ToolCall { id, name, .. } => {
                    call_ids.insert(name, id);
                }
                TurnEvent::ToolResult { id, name, .. } => {
                    result_ids.insert(name, id);
                }
                _ => {}
            }
        }

        assert_eq!(call_ids.len(), 2, "expected two pre-executed tool calls");
        assert_eq!(
            result_ids.len(),
            2,
            "expected two pre-executed tool results"
        );
        assert_eq!(call_ids.get("file_read"), result_ids.get("file_read"));
        assert_eq!(call_ids.get("shell"), result_ids.get("shell"));
    }

    #[tokio::test]
    async fn turn_normalizes_user_image_markers_before_provider_call() {
        let seen_user_messages = Arc::new(Mutex::new(Vec::new()));
        let provider = Box::new(MultimodalCaptureProvider {
            seen_user_messages: seen_user_messages.clone(),
            streamed: false,
        });

        let temp = tempfile::tempdir().expect("tempdir");
        let image_path = temp.path().join("agent-turn.png");
        // A real 1x1 PNG: content validation drops undecodable bytes, so a
        // bare signature would be skipped before reaching the provider.
        std::fs::write(
            &image_path,
            [
                0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
                0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
                0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78,
                0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0xC9, 0xFE, 0x92,
                0xEF, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
            ],
        )
        .expect("write fixture");

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .multimodal_config(zeroclaw_config::schema::MultimodalConfig::default())
            .build()
            .expect("agent builder should succeed with valid config");

        agent
            .turn(&format!(
                "inspect [IMAGE:{}]",
                image_path.display().to_string()
            ))
            .await
            .expect("turn should succeed");

        let seen = seen_user_messages.lock();
        let last = seen.last().expect("provider should receive a user message");
        assert!(
            last.contains("data:image/png;base64,"),
            "expected normalized data URI in provider request, got: {last}"
        );
    }

    #[tokio::test]
    async fn turn_streamed_normalizes_user_image_markers_before_provider_call() {
        let seen_user_messages = Arc::new(Mutex::new(Vec::new()));
        let provider = Box::new(MultimodalCaptureProvider {
            seen_user_messages: seen_user_messages.clone(),
            streamed: true,
        });

        let temp = tempfile::tempdir().expect("tempdir");
        let image_path = temp.path().join("agent-stream.png");
        // A real 1x1 PNG: content validation drops undecodable bytes, so a
        // bare signature would be skipped before reaching the provider.
        std::fs::write(
            &image_path,
            [
                0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
                0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
                0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78,
                0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0xC9, 0xFE, 0x92,
                0xEF, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
            ],
        )
        .expect("write fixture");

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .multimodal_config(zeroclaw_config::schema::MultimodalConfig::default())
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(8);
        agent
            .turn_streamed(
                &format!("inspect [IMAGE:{}]", image_path.display().to_string()),
                event_tx,
                None,
            )
            .await
            .expect("turn_streamed should succeed");

        let seen = seen_user_messages.lock();
        let last = seen.last().expect("provider should receive a user message");
        assert!(
            last.contains("data:image/png;base64,"),
            "expected normalized data URI in provider request, got: {last}"
        );
    }

    fn trim_history_test_agent(max_history_turns: usize, observer: Arc<dyn Observer>) -> Agent {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let agent_config = zeroclaw_config::schema::AliasedAgentConfig {
            resolved: zeroclaw_config::schema::ResolvedRuntime::default(),
            ..zeroclaw_config::schema::AliasedAgentConfig::default()
        };

        Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(vec![]),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .config(agent_config)
            .structured_max_history_turns(max_history_turns)
            .build()
            .expect("agent builder should succeed with valid config")
    }

    #[test]
    fn replace_history_suffix_is_atomic_on_structural_mismatch() {
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = trim_history_test_agent(32, observer);
        agent.history = vec![
            ConversationMessage::Chat(ChatMessage::user("old")),
            ConversationMessage::Chat(ChatMessage::assistant("finished")),
        ];
        let expected = agent.history[1..].to_vec();
        let replacement = vec![ConversationMessage::Chat(ChatMessage::assistant("safe"))];

        assert!(agent.replace_history_suffix(&expected, replacement.clone()));
        assert!(matches!(
            agent.history.last(),
            Some(ConversationMessage::Chat(message)) if message.content == "safe"
        ));

        let before = agent.history.clone();
        assert!(!agent.replace_history_suffix(
            &[ConversationMessage::Chat(ChatMessage::assistant("wrong"))],
            vec![ConversationMessage::Chat(ChatMessage::assistant("partial"))],
        ));
        assert_eq!(
            serde_json::to_value(&agent.history).unwrap(),
            serde_json::to_value(&before).unwrap(),
            "a mismatch must not partially mutate"
        );
    }

    fn seed_old_trim_test_turn(agent: &mut Agent) {
        agent.history = vec![
            ConversationMessage::Chat(ChatMessage::system("system")),
            ConversationMessage::Chat(ChatMessage::user("old user")),
            ConversationMessage::Chat(ChatMessage::assistant("old assistant")),
        ];
    }

    fn assert_old_trim_test_turn_was_removed(agent: &Agent) {
        assert!(agent.history_has_trim_breadcrumb);
        assert!(!agent.history.iter().any(|message| matches!(
            message,
            ConversationMessage::Chat(chat)
                if chat.content == "old user" || chat.content == "old assistant"
        )));
    }

    fn drain_history_trim_events(event_rx: &mut tokio::sync::mpsc::Receiver<TurnEvent>) -> usize {
        let mut count = 0;
        while let Ok(event) = event_rx.try_recv() {
            if matches!(event, TurnEvent::HistoryTrimmed { .. }) {
                count += 1;
            }
        }
        count
    }

    fn push_trim_history_tool_exchange(agent: &mut Agent, index: usize) {
        use zeroclaw_providers::{ToolCall, ToolResultMessage};

        let tool_call_id = format!("trim-history-call-{index}");
        agent.history.push(ConversationMessage::AssistantToolCalls {
            text: Some(format!("Calling tool {index}")),
            tool_calls: vec![ToolCall {
                id: tool_call_id.clone(),
                name: "mock".into(),
                arguments: "{}".into(),
                extra_content: None,
            }],
            reasoning_content: None,
        });
        agent
            .history
            .push(ConversationMessage::ToolResults(vec![ToolResultMessage {
                tool_call_id,
                content: format!("result {index}"),
                tool_name: "mock".into(),
            }]));
    }

    #[test]
    fn trim_history_does_not_count_tool_rows_as_turns() {
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = trim_history_test_agent(50, observer);
        agent
            .history
            .push(ConversationMessage::Chat(ChatMessage::user("start")));
        for index in 1..=31 {
            push_trim_history_tool_exchange(&mut agent, index);
        }
        agent
            .history
            .push(ConversationMessage::Chat(ChatMessage::assistant("done")));

        let _ = agent.trim_history(None);

        assert_eq!(
            agent.history.len(),
            64,
            "tool rows within one turn must not consume the turn limit"
        );
        assert!(matches!(
            agent.history.first(),
            Some(ConversationMessage::Chat(message))
                if message.role == "user" && message.content == "start"
        ));
        assert!(matches!(
            agent.history.last(),
            Some(ConversationMessage::Chat(message))
                if message.role == "assistant" && message.content == "done"
        ));
        for (index, pair) in agent.history[1..63].as_chunks::<2>().0.iter().enumerate() {
            let expected_id = format!("trim-history-call-{}", index + 1);
            match pair {
                [
                    ConversationMessage::AssistantToolCalls { tool_calls, .. },
                    ConversationMessage::ToolResults(results),
                ] => {
                    assert_eq!(tool_calls.len(), 1);
                    assert_eq!(results.len(), 1);
                    assert_eq!(tool_calls[0].id, expected_id);
                    assert_eq!(results[0].tool_call_id, expected_id);
                }
                _ => panic!("tool exchange {} was split or reordered", index + 1),
            }
        }
    }

    #[test]
    fn trim_history_drops_old_turn_with_breadcrumb_and_observer_event() {
        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut agent = trim_history_test_agent(1, observer);
        agent.history = vec![
            ConversationMessage::Chat(ChatMessage::system("system")),
            ConversationMessage::Chat(ChatMessage::user("old user")),
            ConversationMessage::Chat(ChatMessage::assistant("old assistant")),
            ConversationMessage::Chat(ChatMessage::user("new user")),
            ConversationMessage::Chat(ChatMessage::assistant("new assistant")),
        ];

        let _ = agent.trim_history(None);

        let breadcrumb = crate::i18n::get_required_cli_string("history-trim-breadcrumb");
        assert!(matches!(
            agent.history.first(),
            Some(ConversationMessage::Chat(message))
                if message.role == "system"
        ));
        assert!(matches!(
            agent.history.get(1),
            Some(ConversationMessage::Chat(message))
                if message.role == "user" && message.content == breadcrumb
        ));
        assert_eq!(
            agent
                .history
                .iter()
                .filter(|message| matches!(
                    message,
                    ConversationMessage::Chat(chat) if chat.content == breadcrumb
                ))
                .count(),
            1,
            "trim breadcrumb must be inserted exactly once"
        );
        assert!(matches!(
            agent.history.get(2),
            Some(ConversationMessage::Chat(message))
                if message.role == "user" && message.content == "new user"
        ));
        assert!(matches!(
            agent.history.get(3),
            Some(ConversationMessage::Chat(message))
                if message.role == "assistant" && message.content == "new assistant"
        ));
        assert_eq!(
            agent.history.len(),
            4,
            "only the complete newest turn remains"
        );

        let trim_events: Vec<_> = capturing
            .events
            .lock()
            .iter()
            .filter_map(|event| match event {
                ObserverEvent::HistoryTrimmed {
                    dropped_messages,
                    kept_turns,
                    reason,
                    ..
                } => Some((*dropped_messages, *kept_turns, reason.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(trim_events.len(), 1, "one observer trim event is required");
        assert_eq!(trim_events[0].0, 2);
        assert_eq!(trim_events[0].1, 1);
        assert_eq!(
            trim_events[0].2,
            crate::i18n::get_required_cli_string("history-trim-reason-message-cap")
        );
    }

    #[tokio::test]
    async fn trim_history_runs_after_direct_tool_loop_provider_error() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let config = zeroclaw_config::schema::AliasedAgentConfig {
            resolved: zeroclaw_config::schema::ResolvedRuntime::default(),
            ..Default::default()
        };
        let mut agent = Agent::builder()
            .model_provider(Box::new(ToolThenFailingModelProvider {
                calls: std::sync::atomic::AtomicUsize::new(0),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .model_name("test-model".into())
            .config(config)
            .structured_max_history_turns(1)
            .build()
            .expect("agent builder should succeed with valid config");
        agent.history = vec![
            ConversationMessage::Chat(ChatMessage::system("system")),
            ConversationMessage::Chat(ChatMessage::user("old request")),
            ConversationMessage::Chat(ChatMessage::assistant("old answer")),
        ];

        let error = agent
            .turn("new request")
            .await
            .expect_err("second provider call should fail");

        assert!(
            error
                .to_string()
                .contains("provider unavailable after tool")
        );
        assert!(agent.history_has_trim_breadcrumb);
        assert!(!agent.history.iter().any(|message| matches!(
            message,
            ConversationMessage::Chat(chat)
                if chat.content == "old request" || chat.content == "old answer"
        )));
        assert!(agent.history.iter().any(|message| matches!(
            message,
            ConversationMessage::Chat(chat)
                if chat.role == "user" && chat.content.contains("new request")
        )));
        assert!(agent.history.windows(2).any(|pair| matches!(
            pair,
            [
                ConversationMessage::AssistantToolCalls { tool_calls, .. },
                ConversationMessage::ToolResults(results),
            ] if tool_calls[0].id == "error-path-call"
                && results[0].tool_call_id == "error-path-call"
        )));
        assert_eq!(
            capturing
                .events
                .lock()
                .iter()
                .filter(|event| matches!(event, ObserverEvent::HistoryTrimmed { .. }))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn trim_history_runs_after_direct_vision_resolution_error() {
        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut agent = trim_history_test_agent(1, observer);
        seed_old_trim_test_turn(&mut agent);

        let error = agent
            .turn("inspect [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC]")
            .await
            .expect_err("missing vision support should fail before provider dispatch");

        let capability_error = error
            .downcast_ref::<zeroclaw_providers::ProviderCapabilityError>()
            .expect("vision refusal must retain its structured capability error");
        assert_eq!(capability_error.capability, "vision");
        assert_old_trim_test_turn_was_removed(&agent);
        assert_eq!(
            capturing
                .events
                .lock()
                .iter()
                .filter(|event| matches!(event, ObserverEvent::HistoryTrimmed { .. }))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn trim_history_runs_after_streamed_vision_resolution_error() {
        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut agent = trim_history_test_agent(1, observer);
        seed_old_trim_test_turn(&mut agent);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(8);

        let error = agent
            .turn_streamed(
                "inspect [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC]",
                event_tx,
                None,
            )
            .await
            .expect_err("missing vision support should fail before provider dispatch");

        let capability_error = error
            .downcast_ref::<zeroclaw_providers::ProviderCapabilityError>()
            .expect("vision refusal must retain its structured capability error");
        assert_eq!(capability_error.capability, "vision");
        assert_old_trim_test_turn_was_removed(&agent);
        assert_eq!(drain_history_trim_events(&mut event_rx), 1);
    }

    #[tokio::test]
    async fn trim_history_runs_after_direct_system_prompt_rebuild_error() {
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = trim_history_test_agent(1, observer);
        seed_old_trim_test_turn(&mut agent);
        agent.prompt_builder =
            SystemPromptBuilder::default().add_section(Box::new(FailingPromptSection));

        let error = agent
            .turn("new user")
            .await
            .expect_err("synthetic prompt rebuild should fail");

        assert!(
            error
                .to_string()
                .contains("synthetic prompt rebuild failure")
        );
        assert_old_trim_test_turn_was_removed(&agent);
    }

    #[tokio::test]
    async fn trim_history_runs_after_streamed_system_prompt_rebuild_error() {
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = trim_history_test_agent(1, observer);
        seed_old_trim_test_turn(&mut agent);
        agent.prompt_builder =
            SystemPromptBuilder::default().add_section(Box::new(FailingPromptSection));
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(8);

        let error = agent
            .turn_streamed("new user", event_tx, None)
            .await
            .expect_err("synthetic prompt rebuild should fail");

        assert!(
            error
                .to_string()
                .contains("synthetic prompt rebuild failure")
        );
        assert_old_trim_test_turn_was_removed(&agent);
        assert_eq!(drain_history_trim_events(&mut event_rx), 1);
    }

    #[tokio::test]
    async fn trim_history_runs_before_streamed_round_loop_exhaustion_error() {
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = trim_history_test_agent(1, observer);
        agent.config.resolved.max_tool_iterations = 0;
        seed_old_trim_test_turn(&mut agent);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(8);

        let error = agent
            .turn_streamed("new user", event_tx, None)
            .await
            .expect_err("zero rounds should return the exhaustion error");

        assert!(
            error
                .to_string()
                .contains("exceeded maximum tool iterations (0)")
        );
        assert_old_trim_test_turn_was_removed(&agent);
        assert_eq!(drain_history_trim_events(&mut event_rx), 1);
    }

    #[test]
    fn trim_history_log_uses_canonical_attribution() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let hook_preexisting = zeroclaw_log::current_broadcast_hook().is_some();
        let mut log_rx = zeroclaw_log::subscribe_or_install();
        let subscribed_hook = zeroclaw_log::current_broadcast_hook();
        while log_rx.try_recv().is_ok() {}

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = trim_history_test_agent(1, observer);
        agent.agent_alias = "trim-test-agent".into();
        agent.channel_name = "trim-test-channel".into();
        agent.history = vec![
            ConversationMessage::Chat(ChatMessage::system("system")),
            ConversationMessage::Chat(ChatMessage::user("old user")),
            ConversationMessage::Chat(ChatMessage::assistant("old assistant")),
            ConversationMessage::Chat(ChatMessage::user("new user")),
            ConversationMessage::Chat(ChatMessage::assistant("new assistant")),
        ];

        let trim_notice = agent
            .trim_history(Some("trim-test-turn"))
            .map(|notice| notice.dropped_messages);

        let mut selected = None;
        let mut candidates = Vec::new();
        let mut received = 0_usize;
        let mut lagged_reports = 0_usize;
        let mut lagged_events = 0_u64;
        let mut closed = false;
        // `record_event` sends to the hook synchronously, so by now the trim
        // event is either in this channel or it never will be; waiting cannot
        // bring it back. The bounded wait only keeps reading while other
        // threads' events are still arriving, so the counts reported below
        // describe a settled channel rather than a single snapshot. The
        // deadline is checked on every read because parallel tests can keep
        // the channel from ever reporting `Empty`.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while selected.is_none() && std::time::Instant::now() < deadline {
            match log_rx.try_recv() {
                Ok(value) => {
                    received += 1;
                    if value.get("message").and_then(serde_json::Value::as_str)
                        == Some("trim_history: dropped oldest whole turns")
                    {
                        if value.get("trace_id").and_then(serde_json::Value::as_str)
                            == Some("trim-test-turn")
                        {
                            selected = Some(value.clone());
                        }
                        candidates.push(value);
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(skipped)) => {
                    lagged_reports += 1;
                    lagged_events += skipped;
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                    closed = true;
                    break;
                }
            }
        }
        let value = selected.unwrap_or_else(|| {
            // Name which link dropped the event: the trim itself, the capture
            // layer, the hook this receiver is attached to, or the ring buffer.
            let current_hook = zeroclaw_log::current_broadcast_hook();
            let same_hook = match (&subscribed_hook, &current_hook) {
                (Some(subscribed), Some(current)) => Some(subscribed.same_channel(current)),
                _ => None,
            };
            panic!(
                "trim LogEvent with trace_id=trim-test-turn was not captured\n\
                 trim_history dropped messages: {trim_notice:?} (None = nothing trimmed, nothing logged)\n\
                 capture layer active on this thread: {}\n\
                 DEBUG enabled for zeroclaw_log_event: {}\n\
                 hook already installed before subscribing: {hook_preexisting}\n\
                 current hook is the subscribed hook: {same_hook:?} (None = hook missing)\n\
                 receivers on current hook: {:?}\n\
                 events received: {received}; lagged reports: {lagged_reports}, events skipped: {lagged_events}; closed: {closed}\n\
                 candidates: {candidates:#?}",
                zeroclaw_log::__private_test_capture_layer_active(),
                zeroclaw_log::debug_enabled(),
                current_hook.as_ref().map(tokio::sync::broadcast::Sender::receiver_count),
            )
        });
        let event: zeroclaw_log::LogEvent =
            serde_json::from_value(value).expect("captured trim event should deserialize");

        assert_eq!(event.zeroclaw.get("agent_alias"), Some("trim-test-agent"));
        assert_eq!(
            event.zeroclaw.get("channel_type"),
            Some("trim-test-channel")
        );
        assert_eq!(event.zeroclaw.get("channel"), None);
        assert_eq!(event.trace_id.as_deref(), Some("trim-test-turn"));
        assert_eq!(
            event
                .attributes
                .get("max_history_turns")
                .and_then(serde_json::Value::as_u64),
            Some(1),
            "the configured whole-turn cap should be logged"
        );
        assert!(event.attributes.get("agent_alias").is_none());
        assert!(event.attributes.get("channel").is_none());
        assert!(event.attributes.get("turn_id").is_none());

        zeroclaw_log::clear_broadcast_hook();
    }

    #[tokio::test]
    async fn trim_history_streamed_turn_forwards_single_hard_cap_event() {
        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut agent = trim_history_test_agent(1, observer);
        agent.history = vec![
            ConversationMessage::Chat(ChatMessage::system("system")),
            ConversationMessage::Chat(ChatMessage::user("old user")),
            ConversationMessage::Chat(ChatMessage::assistant("old assistant")),
        ];
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(16);

        agent
            .turn_streamed("new user", event_tx, None)
            .await
            .expect("streamed turn should succeed");

        let mut trim_events = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::HistoryTrimmed {
                dropped_messages,
                dropped_turns,
                kept_turns,
                reason,
                ..
            } = event
            {
                trim_events.push((dropped_messages, dropped_turns, kept_turns, reason));
            }
        }
        assert_eq!(trim_events.len(), 1, "one streamed trim event is required");
        assert_eq!(trim_events[0].0, 2);
        assert_eq!(trim_events[0].1, 1);
        assert_eq!(trim_events[0].2, 1);
        assert_eq!(
            trim_events[0].3,
            crate::i18n::get_required_cli_string("history-trim-reason-message-cap")
        );
        assert!(capturing.events.lock().iter().any(|event| matches!(
            event,
            ObserverEvent::HistoryTrimmed {
                turn_id: Some(_),
                ..
            }
        )));
    }

    #[tokio::test]
    async fn trim_history_cancel_before_output_retains_synthesized_newest_turn() {
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = trim_history_test_agent(1, observer);
        agent.history = vec![
            ConversationMessage::Chat(ChatMessage::system("system")),
            ConversationMessage::Chat(ChatMessage::user("old user")),
            ConversationMessage::Chat(ChatMessage::assistant("old assistant")),
        ];
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(16);
        let cancel_token = tokio_util::sync::CancellationToken::new();
        cancel_token.cancel();

        let error = agent
            .turn_streamed_with_steering_state("new user", event_tx, Some(cancel_token), None)
            .await
            .expect_err("pre-cancelled streamed turn should return cancellation");

        let breadcrumb = crate::i18n::get_required_cli_string("history-trim-breadcrumb");
        let interruption = crate::i18n::get_required_cli_string("turn-interrupted-by-user");
        assert!(crate::agent::loop_::is_tool_loop_cancelled(&error.error));
        assert_eq!(error.committed_response, interruption);
        assert_eq!(agent.history.len(), 4);
        assert!(matches!(
            agent.history.first(),
            Some(ConversationMessage::Chat(message))
                if message.role == "system"
        ));
        assert!(matches!(
            agent.history.get(1),
            Some(ConversationMessage::Chat(message))
                if message.role == "user" && message.content == breadcrumb
        ));
        assert!(matches!(
            agent.history.get(2),
            Some(ConversationMessage::Chat(message))
                if message.role == "user" && message.content.contains("new user")
        ));
        assert!(matches!(
            agent.history.last(),
            Some(ConversationMessage::Chat(message))
                if message.role == "assistant" && message.content == interruption
        ));
        assert!(!agent.history.iter().any(|message| matches!(
            message,
            ConversationMessage::Chat(chat)
                if chat.content == "old user" || chat.content == "old assistant"
        )));

        let mut trim_events = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::HistoryTrimmed {
                dropped_messages,
                kept_turns,
                ..
            } = event
            {
                trim_events.push((dropped_messages, kept_turns));
            }
        }
        assert_eq!(trim_events, vec![(2, 1)]);
    }

    // ── Duplicate narration guard ────────────────────────────────────

    #[tokio::test]
    async fn narration_with_tool_calls_produces_no_consecutive_assistant_entries() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                text: Some("I will echo the message.".into()),
                tool_calls: vec![zeroclaw_providers::ToolCall {
                    id: "tc1".into(),
                    name: "echo".into(),
                    arguments: "{}".into(),
                    extra_content: None,
                }],
                usage: None,
                reasoning_content: None,
            }]),
        });

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        agent.turn("hi").await.unwrap();

        let history = agent.history();
        for window in history.windows(2) {
            let prev_is_assistant_chat = matches!(
                &window[0],
                ConversationMessage::Chat(m) if m.role == "assistant"
            );
            let next_is_tool_calls =
                matches!(&window[1], ConversationMessage::AssistantToolCalls { .. });
            assert!(
                !(prev_is_assistant_chat && next_is_tool_calls),
                "history contains Chat(assistant) immediately before AssistantToolCalls — \
                 duplicate narration push was not removed"
            );
        }
    }

    /// Streaming mock that emits narration text + tool call on the first turn,
    /// then a plain text response on the second. Used to verify the streaming
    /// path has the same duplicate-narration guard as the blocking path.
    struct NarrationStreamModelProvider {
        call_count: Arc<Mutex<usize>>,
    }

    #[async_trait]
    impl ModelProvider for NarrationStreamModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("ok".into())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            Ok(zeroclaw_providers::ChatResponse {
                text: Some("done".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            })
        }

        fn supports_native_tools(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: zeroclaw_providers::traits::StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_providers::traits::StreamResult<zeroclaw_providers::traits::StreamEvent>,
        > {
            use futures_util::stream::{self, StreamExt};
            let mut count = self.call_count.lock();
            *count += 1;
            if *count == 1 {
                stream::iter(vec![
                    Ok(zeroclaw_providers::traits::StreamEvent::TextDelta(
                        zeroclaw_providers::traits::StreamChunk {
                            delta: "I will echo the message.".into(),
                            is_final: false,
                            reasoning: None,
                            token_count: 0,
                        },
                    )),
                    Ok(zeroclaw_providers::traits::StreamEvent::ToolCall(
                        zeroclaw_providers::ToolCall {
                            id: "tc1".into(),
                            name: "echo".into(),
                            arguments: "{}".into(),
                            extra_content: None,
                        },
                    )),
                    Ok(zeroclaw_providers::traits::StreamEvent::Final),
                ])
                .boxed()
            } else {
                stream::iter(vec![
                    Ok(zeroclaw_providers::traits::StreamEvent::TextDelta(
                        zeroclaw_providers::traits::StreamChunk {
                            delta: "done".into(),
                            is_final: false,
                            reasoning: None,
                            token_count: 0,
                        },
                    )),
                    Ok(zeroclaw_providers::traits::StreamEvent::Final),
                ])
                .boxed()
            }
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for NarrationStreamModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "NarrationStreamModelProvider"
        }
    }

    #[tokio::test]
    async fn streaming_narration_with_tool_calls_produces_no_consecutive_assistant_entries() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let model_provider = Box::new(NarrationStreamModelProvider {
            call_count: Arc::new(Mutex::new(0)),
        });

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        agent.turn_streamed("hi", event_tx, None).await.unwrap();

        let history = agent.history();
        for window in history.windows(2) {
            let prev_is_assistant_chat = matches!(
                &window[0],
                ConversationMessage::Chat(m) if m.role == "assistant"
            );
            let next_is_tool_calls =
                matches!(&window[1], ConversationMessage::AssistantToolCalls { .. });
            assert!(
                !(prev_is_assistant_chat && next_is_tool_calls),
                "streaming path: history contains Chat(assistant) immediately before \
                 AssistantToolCalls — duplicate narration push was not removed"
            );
        }
    }

    #[tokio::test]
    async fn response_cache_key_uses_full_provider_visible_transcript() {
        let tmp = tempfile::tempdir().expect("temp response cache dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache should initialize"),
        );

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem_a: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let mem_b: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let seen_a = Arc::new(Mutex::new(Vec::new()));
        let seen_b = Arc::new(Mutex::new(Vec::new()));
        let provider_a = Box::new(TranscriptCaptureModelProvider {
            alias: "transcript-a".into(),
            responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                text: Some("from prior transcript".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            }]),
            seen_messages: seen_a.clone(),
        });
        let provider_b = Box::new(TranscriptCaptureModelProvider {
            alias: "transcript-b".into(),
            responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                text: Some("from fresh transcript".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            }]),
            seen_messages: seen_b.clone(),
        });

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent_a = Agent::builder()
            .model_provider(provider_a)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(mem_a)
            .observer(observer.clone())
            .response_cache(Some(cache.clone()))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .model_name("test-model".into())
            .temperature(Some(0.0))
            .build()
            .expect("agent builder should succeed with valid config");
        agent_a.seed_history(&[
            ChatMessage::user("earlier turn"),
            ChatMessage::assistant("earlier answer"),
        ]);

        let mut agent_b = Agent::builder()
            .model_provider(provider_b)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(mem_b)
            .observer(observer)
            .response_cache(Some(cache))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .model_name("test-model".into())
            .temperature(Some(0.0))
            .build()
            .expect("agent builder should succeed with valid config");

        assert_eq!(
            agent_a.turn("same final prompt").await.unwrap(),
            "from prior transcript"
        );
        assert_eq!(
            agent_b.turn("same final prompt").await.unwrap(),
            "from fresh transcript"
        );
        assert_eq!(seen_a.lock().len(), 1);
        assert_eq!(
            seen_b.lock().len(),
            1,
            "fresh transcript must not reuse a cache entry written for a different prior transcript"
        );
    }

    #[tokio::test]
    async fn response_cache_hit_cannot_bypass_cancelling_before_llm_hook() {
        let tmp = tempfile::tempdir().expect("temp response cache dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache should initialize"),
        );
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let memory = || -> Arc<dyn Memory> {
            Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                    .expect("memory creation should succeed"),
            )
        };
        let seed_seen = Arc::new(Mutex::new(Vec::new()));

        let mut seed_agent = Agent::builder()
            .model_provider(Box::new(TranscriptCaptureModelProvider {
                alias: "shared-provider-alias".into(),
                responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                    text: Some("cached answer".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                }]),
                seen_messages: seed_seen,
            }))
            .model_provider_name("provider-a".into())
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(memory())
            .observer(Arc::from(crate::observability::NoopObserver {}))
            .response_cache(Some(cache.clone()))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .model_name("test-model".into())
            .temperature(Some(0.0))
            .turn_datetime(fixed_response_cache_turn_datetime)
            .build()
            .expect("seed agent should build");
        assert_eq!(
            seed_agent.turn("same request").await.unwrap(),
            "cached answer"
        );

        let mut hooks = crate::hooks::HookRunner::new();
        hooks.register(Box::new(CancellingBeforeLlmHook));
        let guarded_seen = Arc::new(Mutex::new(Vec::new()));
        let capturing = Arc::new(CapturingObserver::default());
        let mut guarded_agent = Agent::builder()
            .model_provider(Box::new(TranscriptCaptureModelProvider {
                alias: "shared-provider-alias".into(),
                responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                    text: Some("must not be returned".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                }]),
                seen_messages: guarded_seen.clone(),
            }))
            .model_provider_name("provider-a".into())
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(memory())
            .observer(capturing.clone())
            .response_cache(Some(cache))
            .hook_runner(Some(Arc::new(hooks)))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .model_name("test-model".into())
            .temperature(Some(0.0))
            .turn_datetime(fixed_response_cache_turn_datetime)
            .build()
            .expect("guarded agent should build");

        let error = guarded_agent
            .turn("same request")
            .await
            .expect_err("the request hook must cancel before cache reuse or provider dispatch");
        assert!(error.to_string().contains("blocked by request policy"));
        assert!(
            guarded_seen.lock().is_empty(),
            "a cancelling request hook must prevent provider dispatch"
        );
        assert!(
            !capturing
                .events
                .lock()
                .iter()
                .any(|event| matches!(event, ObserverEvent::LlmRequest { .. })),
            "a cancelling request hook must prevent request announcement"
        );
    }

    #[tokio::test]
    async fn before_llm_hook_mutates_ephemeral_request_and_attributes_selected_model() {
        let tmp = tempfile::tempdir().expect("temp workspace");
        let seen_messages = Arc::new(Mutex::new(Vec::new()));
        let seen_models = Arc::new(Mutex::new(Vec::new()));
        let hook_inputs = Arc::new(Mutex::new(Vec::new()));
        struct RequestCaptureProvider {
            seen_messages: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
            seen_models: Arc<Mutex<Vec<String>>>,
        }
        #[async_trait]
        impl ModelProvider for RequestCaptureProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> Result<String> {
                Ok("provider answer".into())
            }

            async fn chat(
                &self,
                request: ChatRequest<'_>,
                model: &str,
                _temperature: Option<f64>,
            ) -> Result<zeroclaw_providers::ChatResponse> {
                self.seen_messages.lock().push(request.messages.to_vec());
                self.seen_models.lock().push(model.to_string());
                Ok(zeroclaw_providers::ChatResponse {
                    text: Some("provider answer".into()),
                    tool_calls: vec![],
                    usage: Some(zeroclaw_providers::traits::TokenUsage {
                        input_tokens: Some(1_000),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        output_tokens: Some(200),
                    }),
                    reasoning_content: None,
                })
            }
        }
        impl ::zeroclaw_api::attribution::Attributable for RequestCaptureProvider {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "RequestCaptureProvider"
            }
        }

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let memory: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, tmp.path(), None)
                .expect("memory creation should succeed"),
        );
        let mut hooks = crate::hooks::HookRunner::new();
        hooks.register(Box::new(MutatingBeforeLlmHook {
            seen_inputs: hook_inputs.clone(),
        }));
        let capturing = Arc::new(CapturingObserver::default());
        let turn_usage = Arc::new(parking_lot::Mutex::new(
            crate::agent::cost::TurnUsage::default(),
        ));
        let cost_context = crate::agent::cost::ToolLoopCostTrackingContext {
            tracker: None,
            model_provider_pricing: Arc::new(std::collections::HashMap::from([(
                "provider-a".to_string(),
                std::collections::HashMap::from([
                    ("hook-selected-model.input".to_string(), 3.0),
                    ("hook-selected-model.output".to_string(), 15.0),
                ]),
            )])),
            turn_usage: turn_usage.clone(),
            agent_alias: None,
        };
        let mut agent = Agent::builder()
            .model_provider(Box::new(RequestCaptureProvider {
                seen_messages: seen_messages.clone(),
                seen_models: seen_models.clone(),
            }))
            .model_provider_name("provider-a".into())
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(memory)
            .observer(capturing.clone())
            .hook_runner(Some(Arc::new(hooks)))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .model_name("base-model".into())
            .temperature(Some(0.0))
            .turn_datetime(fixed_response_cache_turn_datetime)
            .build()
            .expect("agent should build");

        let answer = crate::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(cost_context), agent.turn("durable user request"))
            .await
            .unwrap();
        assert_eq!(answer, "provider answer");
        let requests = seen_messages.lock();
        let provider_user = requests[0]
            .iter()
            .rev()
            .find(|message| message.role == "user")
            .expect("provider request must contain a user message");
        assert_eq!(provider_user.content, "hook-only provider request");
        assert_eq!(seen_models.lock().as_slice(), ["hook-selected-model"]);
        let hook_inputs = hook_inputs.lock();
        let hook_user = hook_inputs[0]
            .0
            .iter()
            .rev()
            .find(|message| message.role == "user")
            .expect("void hook input must contain a user message");
        assert_eq!(hook_user.content, "hook-only provider request");
        assert_eq!(hook_inputs[0].1, "hook-selected-model");
        let observed_models: Vec<_> = capturing
            .events
            .lock()
            .iter()
            .filter_map(|event| match event {
                ObserverEvent::LlmRequest { model, .. }
                | ObserverEvent::LlmResponse { model, .. } => Some(model.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            observed_models,
            ["hook-selected-model", "hook-selected-model"],
            "request and response telemetry must use the dispatched model"
        );
        let usage = *turn_usage.lock();
        assert_eq!(usage.input_tokens, 1_000);
        assert_eq!(usage.output_tokens, 200);
        assert!(
            (usage.cost_usd - 0.006).abs() < f64::EPSILON,
            "cost tracking must use the hook-selected model's configured rates"
        );

        let durable_user = agent
            .history()
            .iter()
            .find_map(|message| match message {
                ConversationMessage::Chat(chat) if chat.role == "user" => Some(&chat.content),
                _ => None,
            })
            .expect("durable history must retain the user message");
        assert!(durable_user.contains("durable user request"));
        assert!(!durable_user.contains("hook-only provider request"));
    }

    #[tokio::test]
    async fn before_llm_hook_uses_selected_route_for_complete_tool_protocol() {
        let tmp = tempfile::tempdir().expect("temp workspace");
        let default_requests: CapturedToolProtocolRequests = Arc::new(Mutex::new(Vec::new()));
        let text_requests: CapturedToolProtocolRequests = Arc::new(Mutex::new(Vec::new()));
        let router = zeroclaw_providers::router::RouterModelProvider::new(
            "hook-router",
            vec![
                (
                    "default".into(),
                    Box::new(HookProtocolCaptureProvider {
                        supports_native: true,
                        requests: Arc::clone(&default_requests),
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "text".into(),
                    Box::new(HookProtocolCaptureProvider {
                        supports_native: false,
                        requests: Arc::clone(&text_requests),
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            vec![(
                "text".into(),
                zeroclaw_providers::router::Route {
                    provider_name: "text".into(),
                    model: "text-model".into(),
                },
            )],
            "native-model".into(),
        );
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let memory: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, tmp.path(), None)
                .expect("memory creation should succeed"),
        );
        let mut hooks = crate::hooks::HookRunner::new();
        hooks.register(Box::new(SelectingBeforeLlmHook {
            model: "hint:text".into(),
            system_suffix: Some("\n\nHook-owned system mutation.".into()),
        }));
        let mut agent = Agent::builder()
            .model_provider(Box::new(router))
            .model_provider_name("hook-router".into())
            .model_name("native-model".into())
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(memory)
            .observer(Arc::from(crate::observability::NoopObserver {}))
            .hook_runner(Some(Arc::new(hooks)))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .build()
            .expect("agent should build");

        assert_eq!(
            agent.turn("use the selected route").await.unwrap(),
            "routed response"
        );
        assert!(
            default_requests.lock().is_empty(),
            "the pre-hook default route must not receive the request"
        );
        let requests = text_requests.lock();
        assert_eq!(
            requests.len(),
            1,
            "the selected route must receive one request"
        );
        let (model, sent_native_tools, messages) = &requests[0];
        assert_eq!(model, "text-model");
        assert!(
            !sent_native_tools,
            "the text-only selected route must not receive native tool specs"
        );
        let system_prompt = messages
            .iter()
            .find(|message| message.role == "system")
            .expect("provider request must include a system prompt")
            .content
            .as_str();
        assert!(system_prompt.contains("## Tools"));
        assert!(system_prompt.contains("## Tool Use Protocol"));
        assert!(system_prompt.contains("<tool_call>"));
        assert!(system_prompt.contains("echo"));
        assert!(system_prompt.contains("Parameters"));
        assert!(
            system_prompt.contains("Hook-owned system mutation."),
            "the protocol refresh must preserve hook-owned system changes"
        );
    }

    #[tokio::test]
    async fn before_llm_hook_rejects_strict_mixed_selected_route_before_dispatch() {
        let tmp = tempfile::tempdir().expect("temp workspace");
        let default_requests: CapturedToolProtocolRequests = Arc::new(Mutex::new(Vec::new()));
        let native_requests: CapturedToolProtocolRequests = Arc::new(Mutex::new(Vec::new()));
        let text_requests: CapturedToolProtocolRequests = Arc::new(Mutex::new(Vec::new()));
        let mixed = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "mixed",
            vec![
                (
                    "native".into(),
                    Box::new(HookProtocolCaptureProvider {
                        supports_native: true,
                        requests: Arc::clone(&native_requests),
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "text".into(),
                    Box::new(HookProtocolCaptureProvider {
                        supports_native: false,
                        requests: Arc::clone(&text_requests),
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            0,
        );
        let router = zeroclaw_providers::router::RouterModelProvider::new(
            "hook-router",
            vec![
                (
                    "default".into(),
                    Box::new(HookProtocolCaptureProvider {
                        supports_native: true,
                        requests: Arc::clone(&default_requests),
                    }) as Box<dyn ModelProvider>,
                ),
                ("mixed".into(), Box::new(mixed) as Box<dyn ModelProvider>),
            ],
            vec![(
                "mixed".into(),
                zeroclaw_providers::router::Route {
                    provider_name: "mixed".into(),
                    model: "mixed-model".into(),
                },
            )],
            "native-model".into(),
        );
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let memory: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, tmp.path(), None)
                .expect("memory creation should succeed"),
        );
        let mut hooks = crate::hooks::HookRunner::new();
        hooks.register(Box::new(SelectingBeforeLlmHook {
            model: "hint:mixed".into(),
            system_suffix: None,
        }));
        let config = zeroclaw_config::schema::AliasedAgentConfig {
            resolved: zeroclaw_config::schema::ResolvedRuntime {
                strict_tool_parsing: true,
                ..Default::default()
            },
            ..zeroclaw_config::schema::AliasedAgentConfig::default()
        };
        let mut agent = Agent::builder()
            .model_provider(Box::new(router))
            .model_provider_name("hook-router".into())
            .model_name("native-model".into())
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(memory)
            .observer(Arc::from(crate::observability::NoopObserver {}))
            .hook_runner(Some(Arc::new(hooks)))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .config(config)
            .workspace_dir(tmp.path().to_path_buf())
            .build()
            .expect("agent should build");

        let error = agent
            .turn("use the selected mixed route")
            .await
            .expect_err("strict mixed selected route must fail before dispatch");
        assert!(
            error
                .to_string()
                .contains("Strict tool parsing cannot run a fallback chain"),
            "unexpected error: {error}"
        );
        assert!(default_requests.lock().is_empty());
        assert!(native_requests.lock().is_empty());
        assert!(text_requests.lock().is_empty());
    }

    #[tokio::test]
    async fn before_llm_hook_selected_model_attributes_provider_failure() {
        let tmp = tempfile::tempdir().expect("temp workspace");
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let memory: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, tmp.path(), None)
                .expect("memory creation should succeed"),
        );
        let mut hooks = crate::hooks::HookRunner::new();
        hooks.register(Box::new(MutatingBeforeLlmHook {
            seen_inputs: Arc::new(Mutex::new(Vec::new())),
        }));
        let capturing = Arc::new(CapturingObserver::default());
        let mut agent = Agent::builder()
            .model_provider(Box::new(FailingModelProvider))
            .model_provider_name("provider-a".into())
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(memory)
            .observer(capturing.clone())
            .hook_runner(Some(Arc::new(hooks)))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(tmp.path().to_path_buf())
            .model_name("base-model".into())
            .temperature(Some(0.0))
            .turn_datetime(fixed_response_cache_turn_datetime)
            .build()
            .expect("agent should build");

        agent
            .turn("durable user request")
            .await
            .expect_err("provider failure must surface");

        let events = capturing.events.lock();
        let observed: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ObserverEvent::LlmRequest { model, .. } => Some((model.as_str(), None)),
                ObserverEvent::LlmResponse { model, success, .. } => {
                    Some((model.as_str(), Some(*success)))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            observed,
            [
                ("hook-selected-model", None),
                ("hook-selected-model", Some(false)),
            ],
            "request and failure telemetry must use the dispatched model"
        );
    }

    #[tokio::test]
    async fn response_cache_separates_configured_provider_identity() {
        let tmp = tempfile::tempdir().expect("temp response cache dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache should initialize"),
        );
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let memory = || -> Arc<dyn Memory> {
            Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, tmp.path(), None)
                    .expect("memory creation should succeed"),
            )
        };
        let seen_a = Arc::new(Mutex::new(Vec::new()));
        let seen_b = Arc::new(Mutex::new(Vec::new()));
        let build =
            |provider_alias: &str,
             answer: &str,
             seen: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
             cache: Arc<zeroclaw_memory::response_cache::ResponseCache>| {
                Agent::builder()
                    .model_provider(Box::new(TranscriptCaptureModelProvider {
                        alias: provider_alias.into(),
                        responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                            text: Some(answer.into()),
                            tool_calls: vec![],
                            usage: None,
                            reasoning_content: None,
                        }]),
                        seen_messages: seen,
                    }))
                    .model_provider_name("provider-family".into())
                    .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                        vec![],
                    ))
                    .memory(memory())
                    .observer(Arc::from(crate::observability::NoopObserver {}))
                    .response_cache(Some(cache))
                    .tool_dispatcher(Box::new(NativeToolDispatcher))
                    .workspace_dir(tmp.path().to_path_buf())
                    .model_name("shared-model".into())
                    .temperature(Some(0.0))
                    .turn_datetime(fixed_response_cache_turn_datetime)
                    .build()
                    .expect("agent should build")
            };

        let mut agent_a = build("work", "answer-a", seen_a.clone(), cache.clone());
        let mut agent_b = build("personal", "answer-b", seen_b.clone(), cache);
        let messages = [ChatMessage::user("same request")];
        let supplied_target = Some((
            agent_b.model_provider_name.as_str(),
            agent_b.model_provider.as_ref(),
        ));
        let routed_key =
            agent_a.response_cache_key_for_messages(&messages, "shared-model", supplied_target);
        assert!(routed_key.is_some());
        assert_eq!(
            routed_key,
            agent_b.response_cache_key_for_messages(&messages, "shared-model", None)
        );
        assert_ne!(
            routed_key,
            agent_a.response_cache_key_for_messages(&messages, "shared-model", None)
        );
        assert_eq!(agent_a.turn("same request").await.unwrap(), "answer-a");
        assert_eq!(agent_b.turn("same request").await.unwrap(), "answer-b");
        assert_eq!(seen_a.lock().len(), 1);
        assert_eq!(seen_b.lock().len(), 1);
    }

    fn context_recovery_cache_agent(
        workspace: &std::path::Path,
        cache: Arc<zeroclaw_memory::response_cache::ResponseCache>,
        calls: Arc<AtomicUsize>,
        answer: &str,
        reject_full_context: bool,
    ) -> Agent {
        let memory: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(
                &zeroclaw_config::schema::MemoryConfig {
                    backend: "none".into(),
                    ..zeroclaw_config::schema::MemoryConfig::default()
                },
                workspace,
                None,
            )
            .expect("memory creation should succeed"),
        );
        Agent::builder()
            .model_provider(Box::new(
                zeroclaw_providers::reliable::ReliableModelProvider::new(
                    "shared-reliable",
                    vec![(
                        "primary".into(),
                        Box::new(ContextWindowModelProvider {
                            calls,
                            answer: answer.into(),
                            reject_full_context,
                        }),
                    )],
                    1,
                    1,
                ),
            ))
            .model_provider_name("provider-family".into())
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(memory)
            .observer(Arc::from(crate::observability::NoopObserver {}))
            .response_cache(Some(cache))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(workspace.to_path_buf())
            .model_name("shared-model".into())
            .temperature(Some(0.0))
            .turn_datetime(fixed_response_cache_turn_datetime)
            .build()
            .expect("agent should build")
    }

    fn seed_context_recovery_history(agent: &mut Agent) {
        agent.seed_history(&[
            ChatMessage::user("older request"),
            ChatMessage::assistant("older answer"),
        ]);
    }

    #[tokio::test]
    async fn response_cache_does_not_store_non_streaming_context_recovery() {
        let tmp = tempfile::tempdir().expect("temp response cache dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache should initialize"),
        );
        let recovering_calls = Arc::new(AtomicUsize::new(0));
        let full_context_calls = Arc::new(AtomicUsize::new(0));
        let mut recovering = context_recovery_cache_agent(
            tmp.path(),
            cache.clone(),
            recovering_calls.clone(),
            "truncated answer",
            true,
        );
        let mut full_context = context_recovery_cache_agent(
            tmp.path(),
            cache,
            full_context_calls.clone(),
            "full-context answer",
            false,
        );
        seed_context_recovery_history(&mut recovering);
        seed_context_recovery_history(&mut full_context);

        assert_eq!(
            recovering.turn("same request").await.unwrap(),
            "truncated answer"
        );
        assert_eq!(recovering_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            full_context.turn("same request").await.unwrap(),
            "full-context answer",
            "the full-context turn must reach its provider instead of reusing the recovered response"
        );
        assert_eq!(full_context_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn response_cache_does_not_store_streamed_context_recovery() {
        let tmp = tempfile::tempdir().expect("temp response cache dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache should initialize"),
        );
        let recovering_calls = Arc::new(AtomicUsize::new(0));
        let full_context_calls = Arc::new(AtomicUsize::new(0));
        let mut recovering = context_recovery_cache_agent(
            tmp.path(),
            cache.clone(),
            recovering_calls.clone(),
            "truncated stream",
            true,
        );
        let mut full_context = context_recovery_cache_agent(
            tmp.path(),
            cache,
            full_context_calls.clone(),
            "full-context stream",
            false,
        );
        seed_context_recovery_history(&mut recovering);
        seed_context_recovery_history(&mut full_context);
        let (event_tx_a, _event_rx_a) = tokio::sync::mpsc::channel(32);
        let (event_tx_b, _event_rx_b) = tokio::sync::mpsc::channel(32);

        assert_eq!(
            recovering
                .turn_streamed("same request", event_tx_a, None)
                .await
                .unwrap()
                .0,
            "truncated stream"
        );
        assert_eq!(recovering_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            full_context
                .turn_streamed("same request", event_tx_b, None)
                .await
                .unwrap()
                .0,
            "full-context stream",
            "the streamed full-context turn must reach its provider instead of reusing the recovered response"
        );
        assert_eq!(full_context_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn response_cache_bypasses_non_streaming_provider_failover() {
        let tmp = tempfile::tempdir().expect("temp response cache dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache should initialize"),
        );
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let memory = || -> Arc<dyn Memory> {
            Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, tmp.path(), None)
                    .expect("memory creation should succeed"),
            )
        };
        let build = |answer: &str| {
            Agent::builder()
                .model_provider(Box::new(
                    zeroclaw_providers::reliable::ReliableModelProvider::new(
                        "shared-reliable",
                        vec![
                            (
                                "primary".into(),
                                Box::new(AlwaysFailModelProvider {
                                    calls: primary_calls.clone(),
                                }),
                            ),
                            (
                                "fallback".into(),
                                Box::new(CountingAnswerModelProvider {
                                    calls: fallback_calls.clone(),
                                    answer: answer.into(),
                                }),
                            ),
                        ],
                        0,
                        1,
                    ),
                ))
                .model_provider_name("provider-family".into())
                .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![],
                ))
                .memory(memory())
                .observer(Arc::from(crate::observability::NoopObserver {}))
                .response_cache(Some(cache.clone()))
                .tool_dispatcher(Box::new(NativeToolDispatcher))
                .workspace_dir(tmp.path().to_path_buf())
                .model_name("shared-model".into())
                .temperature(Some(0.0))
                .turn_datetime(fixed_response_cache_turn_datetime)
                .build()
                .expect("agent should build")
        };

        let mut first = build("fallback-a");
        let mut second = build("fallback-b");
        assert!(
            first
                .turn("same request")
                .await
                .unwrap()
                .contains("fallback-a")
        );
        assert!(
            second
                .turn("same request")
                .await
                .unwrap()
                .contains("fallback-b")
        );
        assert_eq!(primary_calls.load(Ordering::SeqCst), 2);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn response_cache_bypasses_streamed_provider_failover() {
        let tmp = tempfile::tempdir().expect("temp response cache dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache should initialize"),
        );
        let primary_calls = Arc::new(AtomicUsize::new(0));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let memory = || -> Arc<dyn Memory> {
            Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, tmp.path(), None)
                    .expect("memory creation should succeed"),
            )
        };
        let build = |answer: &str| {
            Agent::builder()
                .model_provider(Box::new(
                    zeroclaw_providers::reliable::ReliableModelProvider::new(
                        "shared-reliable",
                        vec![
                            (
                                "primary".into(),
                                Box::new(AlwaysFailModelProvider {
                                    calls: primary_calls.clone(),
                                }),
                            ),
                            (
                                "fallback".into(),
                                Box::new(CountingAnswerModelProvider {
                                    calls: fallback_calls.clone(),
                                    answer: answer.into(),
                                }),
                            ),
                        ],
                        0,
                        1,
                    ),
                ))
                .model_provider_name("provider-family".into())
                .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![],
                ))
                .memory(memory())
                .observer(Arc::from(crate::observability::NoopObserver {}))
                .response_cache(Some(cache.clone()))
                .tool_dispatcher(Box::new(NativeToolDispatcher))
                .workspace_dir(tmp.path().to_path_buf())
                .model_name("shared-model".into())
                .temperature(Some(0.0))
                .turn_datetime(fixed_response_cache_turn_datetime)
                .build()
                .expect("agent should build")
        };

        let mut first = build("fallback-a");
        let mut second = build("fallback-b");
        let (event_tx_a, _event_rx_a) = tokio::sync::mpsc::channel(32);
        let (event_tx_b, _event_rx_b) = tokio::sync::mpsc::channel(32);
        let first_response = first
            .turn_streamed("same request", event_tx_a, None)
            .await
            .unwrap()
            .0;
        let second_response = second
            .turn_streamed("same request", event_tx_b, None)
            .await
            .unwrap()
            .0;
        assert!(first_response.contains("fallback-a"));
        assert!(second_response.contains("fallback-b"));
        assert_eq!(primary_calls.load(Ordering::SeqCst), 2);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn response_cache_bypasses_non_streaming_safeguard_fallback() {
        let tmp = tempfile::tempdir().expect("temp response cache dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache should initialize"),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let memory = || -> Arc<dyn Memory> {
            Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, tmp.path(), None)
                    .expect("memory creation should succeed"),
            )
        };
        let build = |answer: &str| {
            Agent::builder()
                .model_provider(Box::new(CountingSafeguardModelProvider {
                    calls: calls.clone(),
                    answer: answer.into(),
                }))
                .model_provider_name("anthropic".into())
                .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![],
                ))
                .memory(memory())
                .observer(Arc::from(crate::observability::NoopObserver {}))
                .response_cache(Some(cache.clone()))
                .tool_dispatcher(Box::new(NativeToolDispatcher))
                .workspace_dir(tmp.path().to_path_buf())
                .model_name("claude-sonnet-4-6".into())
                .temperature(Some(0.0))
                .turn_datetime(fixed_response_cache_turn_datetime)
                .build()
                .expect("agent should build")
        };

        let mut first = build("first-answer");
        let mut second = build("second-answer");

        let first_resp = first.turn("hello").await.unwrap();
        assert!(first_resp.contains("first-answer"));
        assert!(
            first_resp.contains("server-fallback-model"),
            "non-streaming safeguard fallback turn must append fallback notice"
        );
        let history_text = match first.history.last() {
            Some(ConversationMessage::Chat(chat)) => chat.content.clone(),
            _ => String::new(),
        };
        assert!(
            !history_text.contains("server-fallback-model"),
            "canonical history must not contain appended safeguard notice: {history_text}"
        );

        let second_resp = second.turn("hello").await.unwrap();
        assert!(second_resp.contains("second-answer"));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "safeguard fallback turn must bypass cache and reach the provider"
        );
    }

    #[tokio::test]
    async fn response_cache_bypasses_streamed_safeguard_fallback() {
        let tmp = tempfile::tempdir().expect("temp response cache dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache should initialize"),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let memory = || -> Arc<dyn Memory> {
            Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, tmp.path(), None)
                    .expect("memory creation should succeed"),
            )
        };
        let build = |answer: &str| {
            Agent::builder()
                .model_provider(Box::new(CountingSafeguardModelProvider {
                    calls: calls.clone(),
                    answer: answer.into(),
                }))
                .model_provider_name("anthropic".into())
                .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![],
                ))
                .memory(memory())
                .observer(Arc::from(crate::observability::NoopObserver {}))
                .response_cache(Some(cache.clone()))
                .tool_dispatcher(Box::new(NativeToolDispatcher))
                .workspace_dir(tmp.path().to_path_buf())
                .model_name("claude-sonnet-4-6".into())
                .temperature(Some(0.0))
                .turn_datetime(fixed_response_cache_turn_datetime)
                .build()
                .expect("agent should build")
        };

        let mut first = build("first-stream");
        let mut second = build("second-stream");

        let (event_tx_a, _event_rx_a) = tokio::sync::mpsc::channel(32);
        let (event_tx_b, _event_rx_b) = tokio::sync::mpsc::channel(32);

        let (first_resp, _) = first
            .turn_streamed("hello", event_tx_a, None)
            .await
            .unwrap();
        assert!(first_resp.contains("first-stream"));
        assert!(
            first_resp.contains("server-fallback-model"),
            "streamed turn must append safeguard fallback notice"
        );

        let (second_resp, _) = second
            .turn_streamed("hello", event_tx_b, None)
            .await
            .unwrap();
        assert!(second_resp.contains("second-stream"));
        assert!(
            second_resp.contains("server-fallback-model"),
            "streamed turn must append safeguard fallback notice"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "streamed safeguard fallback turn must bypass cache and reach the provider"
        );
    }

    #[tokio::test]
    async fn response_cache_distinguishes_model_pin_identity() {
        let tmp = tempfile::tempdir().expect("temp response cache dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache should initialize"),
        );
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let memory = || -> Arc<dyn Memory> {
            Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, tmp.path(), None)
                    .expect("memory creation should succeed"),
            )
        };
        let seen_a = Arc::new(Mutex::new(Vec::new()));
        let seen_b = Arc::new(Mutex::new(Vec::new()));
        let seen_c = Arc::new(Mutex::new(Vec::new()));
        let seen_d = Arc::new(Mutex::new(Vec::new()));
        let build = |answer: &str, pinned_model: &str, seen: Arc<Mutex<Vec<Vec<ChatMessage>>>>| {
            let pinned = zeroclaw_providers::model_pin::ModelPinnedProvider::builder("shared-pin")
                .pinned_model(pinned_model)
                .inner(Box::new(TranscriptCaptureModelProvider {
                    alias: "shared-child".into(),
                    responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                        text: Some(answer.into()),
                        tool_calls: vec![],
                        usage: None,
                        reasoning_content: None,
                    }]),
                    seen_messages: seen,
                }))
                .build();
            let reliable = zeroclaw_providers::reliable::ReliableModelProvider::new(
                "shared-reliable",
                vec![("only".into(), Box::new(pinned))],
                0,
                1,
            );
            Agent::builder()
                .model_provider(Box::new(reliable))
                .model_provider_name("provider-family".into())
                .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![],
                ))
                .memory(memory())
                .observer(Arc::from(crate::observability::NoopObserver {}))
                .response_cache(Some(cache.clone()))
                .tool_dispatcher(Box::new(NativeToolDispatcher))
                .workspace_dir(tmp.path().to_path_buf())
                .model_name("requested-model".into())
                .temperature(Some(0.0))
                .turn_datetime(fixed_response_cache_turn_datetime)
                .build()
                .expect("agent should build")
        };

        let mut first = build("pin-a", "model-a", seen_a.clone());
        let mut second = build("pin-b", "model-b", seen_b.clone());
        assert_eq!(first.turn("same request").await.unwrap(), "pin-a");
        assert_eq!(second.turn("same request").await.unwrap(), "pin-b");
        assert_eq!(seen_a.lock().len(), 1);
        assert_eq!(seen_b.lock().len(), 1);

        let mut third = build("stable-pin-a", "requested-model", seen_c.clone());
        let mut fourth = build("stable-pin-b", "requested-model", seen_d.clone());
        assert_eq!(third.turn("stable request").await.unwrap(), "stable-pin-a");
        assert_eq!(fourth.turn("stable request").await.unwrap(), "stable-pin-a");
        assert_eq!(seen_c.lock().len(), 1);
        assert!(
            seen_d.lock().is_empty(),
            "identity-preserving pins must retain ordinary response-cache reuse"
        );
    }

    #[tokio::test]
    async fn response_cache_bypasses_router_hint_remaps() {
        let tmp = tempfile::tempdir().expect("temp response cache dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache should initialize"),
        );
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let memory = || -> Arc<dyn Memory> {
            Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, tmp.path(), None)
                    .expect("memory creation should succeed"),
            )
        };
        let seen_a = Arc::new(Mutex::new(Vec::new()));
        let seen_b = Arc::new(Mutex::new(Vec::new()));
        let seen_c = Arc::new(Mutex::new(Vec::new()));
        let seen_d = Arc::new(Mutex::new(Vec::new()));
        let build = |answer: &str, routed_model: &str, seen: Arc<Mutex<Vec<Vec<ChatMessage>>>>| {
            let router = zeroclaw_providers::router::RouterModelProvider::new(
                "shared-router",
                vec![(
                    "provider.default".into(),
                    Box::new(TranscriptCaptureModelProvider {
                        alias: "shared-child".into(),
                        responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                            text: Some(answer.into()),
                            tool_calls: vec![],
                            usage: None,
                            reasoning_content: None,
                        }]),
                        seen_messages: seen,
                    }),
                )],
                vec![(
                    "fast".into(),
                    zeroclaw_providers::router::Route {
                        provider_name: "provider.default".into(),
                        model: routed_model.into(),
                    },
                )],
                "default-model".into(),
            );
            Agent::builder()
                .model_provider(Box::new(router))
                .model_provider_name("router".into())
                .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![],
                ))
                .memory(memory())
                .observer(Arc::from(crate::observability::NoopObserver {}))
                .response_cache(Some(cache.clone()))
                .tool_dispatcher(Box::new(NativeToolDispatcher))
                .workspace_dir(tmp.path().to_path_buf())
                .model_name("hint:fast".into())
                .temperature(Some(0.0))
                .turn_datetime(fixed_response_cache_turn_datetime)
                .build()
                .expect("agent should build")
        };

        let mut first = build("route-a", "model-a", seen_a.clone());
        let mut second = build("route-b", "model-b", seen_b.clone());
        assert_eq!(first.turn("same request").await.unwrap(), "route-a");
        assert_eq!(second.turn("same request").await.unwrap(), "route-b");
        assert_eq!(seen_a.lock().len(), 1);
        assert_eq!(seen_b.lock().len(), 1);

        let mut third = build("route-c", "model-c", seen_c.clone());
        let mut fourth = build("route-d", "model-d", seen_d.clone());
        let (event_tx_c, _event_rx_c) = tokio::sync::mpsc::channel(32);
        let (event_tx_d, _event_rx_d) = tokio::sync::mpsc::channel(32);
        assert_eq!(
            third
                .turn_streamed("same request", event_tx_c, None)
                .await
                .unwrap()
                .0,
            "route-c"
        );
        assert_eq!(
            fourth
                .turn_streamed("same request", event_tx_d, None)
                .await
                .unwrap()
                .0,
            "route-d"
        );
        assert_eq!(seen_c.lock().len(), 1);
        assert_eq!(seen_d.lock().len(), 1);
    }

    #[tokio::test]
    async fn response_cache_bypasses_native_thinking_overrides() {
        let tmp = tempfile::tempdir().expect("temp response cache dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache should initialize"),
        );
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let memory = || -> Arc<dyn Memory> {
            Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, tmp.path(), None)
                    .expect("memory creation should succeed"),
            )
        };
        let seen_a = Arc::new(Mutex::new(Vec::new()));
        let seen_b = Arc::new(Mutex::new(Vec::new()));
        let build =
            |answer: &str,
             seen: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
             cache: Arc<zeroclaw_memory::response_cache::ResponseCache>| {
                Agent::builder()
                    .model_provider(Box::new(TranscriptCaptureModelProvider {
                        alias: "thinking-provider".into(),
                        responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                            text: Some(answer.into()),
                            tool_calls: vec![],
                            usage: None,
                            reasoning_content: None,
                        }]),
                        seen_messages: seen,
                    }))
                    .model_provider_name("provider-family".into())
                    .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                        vec![],
                    ))
                    .memory(memory())
                    .observer(Arc::from(crate::observability::NoopObserver {}))
                    .response_cache(Some(cache))
                    .tool_dispatcher(Box::new(NativeToolDispatcher))
                    .workspace_dir(tmp.path().to_path_buf())
                    .model_name("shared-model".into())
                    .temperature(Some(0.0))
                    .turn_datetime(fixed_response_cache_turn_datetime)
                    .build()
                    .expect("agent should build")
            };

        let mut agent_a = build("answer-a", seen_a.clone(), cache.clone());
        let mut agent_b = build("answer-b", seen_b.clone(), cache);
        let answer_a = zeroclaw_api::NATIVE_THINKING_OVERRIDE
            .scope(
                Some(zeroclaw_api::model_provider::NativeThinkingParams {
                    budget_tokens: 1_024,
                    display: None,
                }),
                agent_a.turn("same request"),
            )
            .await
            .unwrap();
        let answer_b = zeroclaw_api::NATIVE_THINKING_OVERRIDE
            .scope(
                Some(zeroclaw_api::model_provider::NativeThinkingParams {
                    budget_tokens: 2_048,
                    display: None,
                }),
                agent_b.turn("same request"),
            )
            .await
            .unwrap();

        assert_eq!(answer_a, "answer-a");
        assert_eq!(answer_b, "answer-b");
        assert_eq!(seen_a.lock().len(), 1);
        assert_eq!(seen_b.lock().len(), 1);
    }

    #[tokio::test]
    async fn response_cache_bypasses_requests_that_can_advertise_tools() {
        let tmp = tempfile::tempdir().expect("temp response cache dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache should initialize"),
        );
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let memory = || -> Arc<dyn Memory> {
            Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, tmp.path(), None)
                    .expect("memory creation should succeed"),
            )
        };
        let seen_a = Arc::new(Mutex::new(Vec::new()));
        let seen_b = Arc::new(Mutex::new(Vec::new()));
        let build =
            |answer: &str,
             seen: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
             cache: Arc<zeroclaw_memory::response_cache::ResponseCache>| {
                Agent::builder()
                    .model_provider(Box::new(TranscriptCaptureModelProvider {
                        alias: "tool-capable".into(),
                        responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                            text: Some(answer.into()),
                            tool_calls: vec![],
                            usage: None,
                            reasoning_content: None,
                        }]),
                        seen_messages: seen,
                    }))
                    .model_provider_name("provider-a".into())
                    .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                        vec![Box::new(MockTool)],
                    ))
                    .memory(memory())
                    .observer(Arc::from(crate::observability::NoopObserver {}))
                    .response_cache(Some(cache))
                    .tool_dispatcher(Box::new(NativeToolDispatcher))
                    .workspace_dir(tmp.path().to_path_buf())
                    .model_name("shared-model".into())
                    .temperature(Some(0.0))
                    .turn_datetime(fixed_response_cache_turn_datetime)
                    .build()
                    .expect("agent should build")
            };

        let mut agent_a = build("answer-a", seen_a.clone(), cache.clone());
        let mut agent_b = build("answer-b", seen_b.clone(), cache);
        assert_eq!(agent_a.turn("same request").await.unwrap(), "answer-a");
        assert_eq!(agent_b.turn("same request").await.unwrap(), "answer-b");
        assert_eq!(seen_a.lock().len(), 1);
        assert_eq!(seen_b.lock().len(), 1);
    }

    #[tokio::test]
    async fn response_cache_does_not_cross_serve_memory_conditioned_answers() {
        // A backend whose recall always returns one Core entry with the given
        // content, so injection yields a deterministic, agent-specific preamble.
        // name() != "none" marks it a real, injecting backend for the gate.
        struct FixtureRecallMemory {
            content: String,
        }
        #[async_trait]
        impl Memory for FixtureRecallMemory {
            fn name(&self) -> &str {
                "fixture"
            }
            async fn store(
                &self,
                _: &str,
                _: &str,
                _: MemoryCategory,
                _: Option<&str>,
            ) -> anyhow::Result<()> {
                Ok(())
            }
            async fn recall(
                &self,
                _: &str,
                _: usize,
                _: Option<&str>,
                _: Option<&str>,
                _: Option<&str>,
            ) -> anyhow::Result<Vec<zeroclaw_memory::MemoryEntry>> {
                Ok(vec![zeroclaw_memory::MemoryEntry {
                    principal_id: None,
                    id: "deploy".into(),
                    key: "deploy".into(),
                    content: self.content.clone(),
                    category: MemoryCategory::Core,
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    session_id: None,
                    score: None,
                    namespace: "default".into(),
                    importance: None,
                    superseded_by: None,
                    kind: None,
                    pinned: false,
                    tenant_id: None,
                    agent_alias: None,
                    agent_id: None,
                }])
            }
            async fn get(&self, _: &str) -> anyhow::Result<Option<zeroclaw_memory::MemoryEntry>> {
                Ok(None)
            }
            async fn list(
                &self,
                _: Option<&MemoryCategory>,
                _: Option<&str>,
            ) -> anyhow::Result<Vec<zeroclaw_memory::MemoryEntry>> {
                Ok(vec![])
            }
            async fn forget(&self, _: &str) -> anyhow::Result<bool> {
                Ok(true)
            }
            async fn forget_for_agent(&self, _: &str, _: &str) -> anyhow::Result<bool> {
                Ok(true)
            }
            async fn count(&self) -> anyhow::Result<usize> {
                Ok(1)
            }
            async fn health_check(&self) -> bool {
                true
            }
            async fn store_with_agent(
                &self,
                _: &str,
                _: &str,
                _: MemoryCategory,
                _: Option<&str>,
                _: Option<&str>,
                _: Option<f64>,
                _: Option<&str>,
            ) -> anyhow::Result<()> {
                Ok(())
            }
            async fn recall_for_agents(
                &self,
                _: &[&str],
                query: &str,
                limit: usize,
                session_id: Option<&str>,
                since: Option<&str>,
                until: Option<&str>,
            ) -> anyhow::Result<Vec<zeroclaw_memory::MemoryEntry>> {
                self.recall(query, limit, session_id, since, until).await
            }
        }
        impl ::zeroclaw_api::attribution::Attributable for FixtureRecallMemory {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Memory(
                    ::zeroclaw_api::attribution::MemoryKind::InMemory,
                )
            }
            fn alias(&self) -> &str {
                "FixtureRecallMemory"
            }
        }

        // Frozen clock so both turns share a byte-identical bare transcript (the
        // per-turn `[CURRENT DATE & TIME]` prefix is otherwise second-precision),
        // which is what makes the two pre-injection cache keys collide.
        let fixed = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .unwrap()
            .with_timezone(&chrono::Local);
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});

        let last_user = |seen: &Arc<Mutex<Vec<Vec<ChatMessage>>>>| -> String {
            seen.lock()
                .last()
                .expect("a model call was captured")
                .iter()
                .rev()
                .find(|m| m.role == "user")
                .expect("a user message")
                .content
                .clone()
        };

        let build =
            |mem: Arc<dyn Memory>,
             seen: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
             cache: Arc<zeroclaw_memory::response_cache::ResponseCache>| {
                let provider = Box::new(TranscriptCaptureModelProvider {
                    alias: "memory-regression".into(),
                    responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                        text: Some("answer".into()),
                        tool_calls: vec![],
                        usage: None,
                        reasoning_content: None,
                    }]),
                    seen_messages: seen,
                });
                Agent::builder()
                    .model_provider(provider)
                    .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                        vec![],
                    ))
                    .memory(mem)
                    .observer(observer.clone())
                    .response_cache(Some(cache))
                    .tool_dispatcher(Box::new(NativeToolDispatcher))
                    .workspace_dir(std::path::PathBuf::from("/tmp"))
                    .model_name("test-model".into())
                    .temperature(Some(0.0))
                    .turn_datetime(move || fixed)
                    .build()
                    .expect("agent builder should succeed")
            };

        const PROMPT: &str = "what is the deploy target";

        // Harm case: same prompt, DIFFERENT recalled memory, one shared cache.
        let harm_dir = tempfile::tempdir().expect("cache dir");
        let harm_cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(harm_dir.path(), 60, 100)
                .expect("response cache"),
        );
        let seen_a = Arc::new(Mutex::new(Vec::new()));
        let seen_b = Arc::new(Mutex::new(Vec::new()));
        let mut agent_a = build(
            Arc::new(FixtureRecallMemory {
                content: "the deploy target is prod-3-alpha".into(),
            }),
            seen_a.clone(),
            harm_cache.clone(),
        );
        let mut agent_b = build(
            Arc::new(FixtureRecallMemory {
                content: "the deploy target is prod-9-beta".into(),
            }),
            seen_b.clone(),
            harm_cache.clone(),
        );
        agent_a.turn(PROMPT).await.expect("turn a");
        agent_b.turn(PROMPT).await.expect("turn b");

        assert_eq!(seen_a.lock().len(), 1, "agent A always runs the model");
        assert!(
            last_user(&seen_a).contains("prod-3-alpha"),
            "agent A's model call must see A's injected memory"
        );
        // Pre-fix, B's key equals A's (both pre-injection) so B is served A's
        // prod-3 answer and never runs against its own prod-9 memory.
        assert_eq!(
            seen_b.lock().len(),
            1,
            "agent B must run the model, not reuse A's cache entry keyed on the shared pre-injection transcript"
        );
        assert!(
            last_user(&seen_b).contains("prod-9-beta"),
            "agent B's model call must see B's OWN injected memory, not A's"
        );

        // Control: `none` backend injects nothing, so the two transcripts really
        // are identical and the shared cache DOES hit: the second agent is
        // served from cache and never reaches the model. This proves the harm
        // case is not passing merely because the cache never works.
        let ctrl_dir = tempfile::tempdir().expect("cache dir");
        let ctrl_cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(ctrl_dir.path(), 60, 100)
                .expect("response cache"),
        );
        let none_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let none_mem = || -> Arc<dyn Memory> {
            Arc::from(
                zeroclaw_memory::create_memory(&none_cfg, std::path::Path::new("/tmp"), None)
                    .expect("none memory"),
            )
        };
        let seen_c = Arc::new(Mutex::new(Vec::new()));
        let seen_d = Arc::new(Mutex::new(Vec::new()));
        let mut agent_c = build(none_mem(), seen_c.clone(), ctrl_cache.clone());
        let mut agent_d = build(none_mem(), seen_d.clone(), ctrl_cache.clone());
        agent_c.turn(PROMPT).await.expect("turn c");
        agent_d.turn(PROMPT).await.expect("turn d");
        assert_eq!(seen_c.lock().len(), 1, "agent C always runs the model");
        assert_eq!(
            seen_d.lock().len(),
            0,
            "control: with no injection the identical prompt is served from the shared response cache"
        );
    }

    #[test]
    fn response_cache_key_skips_multimodal_image_markers() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache init"),
        );

        let mut agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(vec![]),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(Arc::from(
                zeroclaw_memory::create_memory(
                    &zeroclaw_config::schema::MemoryConfig {
                        backend: "none".into(),
                        ..zeroclaw_config::schema::MemoryConfig::default()
                    },
                    std::path::Path::new("/tmp"),
                    None,
                )
                .expect("memory"),
            ))
            .observer(Arc::from(crate::observability::NoopObserver {}))
            .response_cache(Some(cache))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .model_name("test-model".into())
            .temperature(Some(0.0))
            .build()
            .expect("agent builder");

        // Plain text messages should produce a cache key.
        let plain_messages = vec![
            ChatMessage::system("system prompt"),
            ChatMessage::user("hello"),
        ];
        let key = agent.response_cache_key_for_messages(&plain_messages, "test-model", None);
        assert!(key.is_some(), "plain text prompt must produce a cache key");

        let structurally_distinct_a = vec![
            ChatMessage::system("s"),
            ChatMessage::user("x|role=4:user;content=1:b"),
        ];
        let structurally_distinct_b = vec![
            ChatMessage::system("s|role=4:user;content=25:x"),
            ChatMessage::user("b"),
        ];
        assert_ne!(
            agent.response_cache_key_for_messages(&structurally_distinct_a, "test-model", None),
            agent.response_cache_key_for_messages(&structurally_distinct_b, "test-model", None),
            "structurally distinct provider requests must not share a cache key"
        );

        let mut activated = crate::tools::ActivatedToolSet::new();
        activated.activate("echo".into(), Arc::new(MockTool));
        agent.activated_tools = Some(Arc::new(std::sync::Mutex::new(activated)));
        let key = agent.response_cache_key_for_messages(&plain_messages, "test-model", None);
        assert!(
            key.is_none(),
            "an activated deferred tool can advertise a schema and must bypass response caching"
        );
        agent.activated_tools = None;

        agent.hook_runner = Some(Arc::new(crate::hooks::HookRunner::new()));
        let key = agent.response_cache_key_for_messages(&plain_messages, "test-model", None);
        assert!(
            key.is_some(),
            "an empty hook runner cannot change the request and must preserve cache eligibility"
        );
        agent.hook_runner = None;

        // Messages containing `[IMAGE:]` must return None (skip cache).
        let multimodal_messages = vec![
            ChatMessage::system("system prompt"),
            ChatMessage::user("describe this image [IMAGE:/tmp/photo.png]"),
        ];
        let key = agent.response_cache_key_for_messages(&multimodal_messages, "test-model", None);
        assert!(
            key.is_none(),
            "multimodal prompt with [IMAGE:] marker must skip response cache"
        );
    }

    #[tokio::test]
    async fn streamed_steering_admission_keeps_per_injection_context() {
        let observations = Arc::new(Mutex::new(Vec::new()));
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let observer = Arc::new(CapturingObserver::default());
        let model_provider = Box::new(StreamingSteeringModelProvider {
            seen_messages: Arc::new(Mutex::new(Vec::new())),
            call_count: AtomicUsize::new(0),
            fail_on_call: None,
            fail_chat_on_call: None,
            fail_after_delta_on_call: None,
            delay_chat_on_call: None,
        });
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer.clone())
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .auto_save(true)
            .build()
            .expect("agent builder should succeed with valid config");

        let first_context =
            steering_context("rpc-1", "actor-a", zeroclaw_api::ingress::Transport::Rpc);
        let second_context = steering_context(
            "gateway-2",
            "actor-b",
            zeroclaw_api::ingress::Transport::Gateway,
        );
        let (steering_tx, mut steering_rx) = tokio::sync::mpsc::channel(4);
        steering_tx
            .send(
                crate::agent::SteeringInput::new("accepted-a").with_ingress(first_context.clone()),
            )
            .await
            .expect("first steering message should enqueue");
        steering_tx
            .send(
                crate::agent::SteeringInput::with_admission(
                    "drop-me",
                    Box::new(|| {
                        crate::agent::SteeringAdmission::Admitted(crate::agent::SteeringPosture {
                            tool_ceiling: Some(Vec::new()),
                            disable_principal_unaware_nested_tools: false,
                            withhold_unrestricted_tools: false,
                        })
                    }),
                )
                .with_ingress(second_context.clone()),
            )
            .await
            .expect("second steering message should enqueue");
        steering_tx
            .send(crate::agent::SteeringInput::new("legacy".to_string()))
            .await
            .expect("legacy steering message should enqueue");

        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let outcome = crate::security::ingress::with_test_policy_probe(
            observations.clone(),
            Some("drop-me".to_string()),
            agent.turn_streamed_with_steering_state(
                "original",
                event_tx,
                None,
                Some(&mut steering_rx),
            ),
        )
        .await
        .expect("steered turn should succeed");

        assert_eq!(
            agent.tool_names(),
            ["echo"],
            "provenance-dropped steering must not narrow the session's tools"
        );
        let observations = observations.lock().clone();
        assert_eq!(
            observations
                .iter()
                .map(|observation| observation.text.as_str())
                .collect::<Vec<_>>(),
            ["accepted-a", "drop-me", "legacy", "original"],
            "the wrapper must admit each injection, then the loop must admit only the original user"
        );
        assert_eq!(observations[0].ingress, Some(first_context));
        assert_eq!(observations[1].ingress, Some(second_context));
        assert!(observations[2].ingress.is_none());
        assert_eq!(
            observations[3].ingress,
            Some(zeroclaw_api::ingress::IngressContext::agent_direct())
        );

        let user_messages: Vec<_> = outcome
            .new_messages
            .iter()
            .filter_map(|message| match message {
                ConversationMessage::Chat(message) if message.role == "user" => {
                    Some(message.content.as_str())
                }
                _ => None,
            })
            .collect();
        assert!(
            user_messages
                .iter()
                .any(|content| content.contains("original"))
        );
        assert!(
            user_messages
                .iter()
                .any(|content| content.contains("accepted-a"))
        );
        assert!(
            user_messages
                .iter()
                .any(|content| content.contains("legacy"))
        );
        assert!(
            user_messages
                .iter()
                .all(|content| !content.contains("drop-me")),
            "a dropped injection must not reach transcript history"
        );

        let memory_stores = observer
            .events
            .lock()
            .iter()
            .filter(|event| matches!(event, ObserverEvent::MemoryStore { .. }))
            .count();
        assert_eq!(
            memory_stores, 3,
            "only the original and two admitted injections should reach auto-save"
        );
    }

    #[tokio::test]
    async fn streamed_steering_drop_only_after_round_does_not_replay_model() {
        let observations = Arc::new(Mutex::new(Vec::new()));
        let seen_messages = Arc::new(Mutex::new(Vec::new()));
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let model_provider = Box::new(StreamingSteeringModelProvider {
            seen_messages: seen_messages.clone(),
            call_count: AtomicUsize::new(0),
            fail_on_call: None,
            fail_chat_on_call: None,
            fail_after_delta_on_call: None,
            delay_chat_on_call: None,
        });
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");
        agent.config.resolved.max_tool_iterations = 2;

        let (steering_tx, mut steering_rx) = tokio::sync::mpsc::channel(4);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let probe_observations = observations.clone();
        let handle = zeroclaw_spawn::spawn!(async move {
            crate::security::ingress::with_test_policy_probe(
                probe_observations,
                Some("drop-late".to_string()),
                agent.turn_streamed_with_steering_state(
                    "original",
                    event_tx,
                    None,
                    Some(&mut steering_rx),
                ),
            )
            .await
        });

        loop {
            match event_rx.recv().await.expect("turn event should arrive") {
                TurnEvent::Chunk { delta } if delta == "draft" => {
                    steering_tx
                        .send(crate::agent::SteeringInput::new("drop-late".to_string()))
                        .await
                        .expect("late steering message should enqueue");
                    break;
                }
                _ => {}
            }
        }

        let outcome = handle
            .await
            .expect("turn task should finish")
            .expect("steered turn should succeed");
        assert_eq!(outcome.response, "draft");
        assert_eq!(
            seen_messages.lock().len(),
            1,
            "a late injection dropped at the wrapper must not trigger another model request"
        );

        let observations = observations.lock().clone();
        assert_eq!(
            observations
                .iter()
                .map(|observation| observation.text.as_str())
                .collect::<Vec<_>>(),
            ["original", "drop-late"]
        );
        let user_messages: Vec<_> = outcome
            .new_messages
            .iter()
            .filter_map(|message| match message {
                ConversationMessage::Chat(message) if message.role == "user" => {
                    Some(message.content.as_str())
                }
                _ => None,
            })
            .collect();
        assert!(
            user_messages
                .iter()
                .all(|content| !content.contains("drop-late")),
            "a late dropped injection must not reach transcript history"
        );
    }

    #[tokio::test]
    async fn turn_streamed_with_steering_commits_streamed_output_before_continuing() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let seen_messages = Arc::new(Mutex::new(Vec::new()));
        let model_provider = Box::new(StreamingSteeringModelProvider {
            seen_messages: seen_messages.clone(),
            call_count: AtomicUsize::new(0),
            fail_on_call: None,
            fail_chat_on_call: None,
            fail_after_delta_on_call: None,
            delay_chat_on_call: None,
        });
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let (steering_tx, mut steering_rx) =
            tokio::sync::mpsc::channel::<crate::agent::SteeringInput>(4);
        // The receiver comes back out of the task alive, as it does for the
        // gateway (which lends `&mut`): only an explicit close, not a drop,
        // can make the late send below fail.
        let handle = zeroclaw_spawn::spawn!(async move {
            let result = agent
                .turn_streamed_with_steering_state("first", event_tx, None, Some(&mut steering_rx))
                .await;
            (result, steering_rx)
        });

        loop {
            match event_rx.recv().await.expect("turn event should arrive") {
                TurnEvent::Chunk { delta } if delta == "draft" => {
                    steering_tx
                        .send("second".into())
                        .await
                        .expect("steering message should enqueue");
                    break;
                }
                _ => {}
            }
        }

        let (outcome, _live_steering_rx) = handle.await.expect("turn task should finish");
        let outcome = outcome.expect("steered turn should succeed");
        assert_eq!(outcome.response, "draftfinal");
        // The turn has ended: a late steer must be refused visibly rather
        // than accepted into a receiver nobody will drain again.
        assert!(
            matches!(
                steering_tx.try_send("late".into()),
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_))
            ),
            "a finished turn must close its steering channel"
        );

        let new_chat_messages: Vec<_> = outcome
            .new_messages
            .iter()
            .filter_map(|msg| match msg {
                ConversationMessage::Chat(message) => {
                    Some((message.role.as_str(), message.content.as_str()))
                }
                _ => None,
            })
            .collect();
        assert!(
            new_chat_messages
                .iter()
                .any(|(role, content)| { *role == "assistant" && *content == "draft" }),
            "already streamed output must be committed before the steering continuation"
        );
        assert!(
            new_chat_messages
                .iter()
                .any(|(role, content)| { *role == "user" && content.contains("second") }),
            "accepted steering must be retained as its own user turn"
        );
        // The steering turn must reach history in the SAME canonical
        // labeled envelope as the initial streamed user message. A bare
        // `[timestamp] text` prefix is the log/API-payload shape this
        // change exists to remove, so assert the exact envelope rather
        // than only that the text survived.
        let committed_steering = new_chat_messages
            .iter()
            .find(|(role, content)| *role == "user" && content.contains("second"))
            .expect("accepted steering must be retained as its own user turn")
            .1;
        assert!(
            committed_steering.starts_with("[CURRENT DATE & TIME: "),
            "committed steering must carry the labeled envelope, got: {committed_steering}"
        );
        assert!(
            committed_steering.ends_with("]\n\nsecond"),
            "committed steering must end with the raw user text after the envelope, got: {committed_steering}"
        );

        let seen = seen_messages.lock();
        assert_eq!(seen.len(), 2);
        let second_call = &seen[1];
        assert!(
            second_call
                .iter()
                .any(|msg| msg.role == "assistant" && msg.content == "draft"),
            "second provider call must see the committed streamed assistant text"
        );
        let provider_steering = second_call
            .iter()
            .filter(|msg| msg.role == "user")
            .find(|msg| msg.content.contains("second"))
            .expect("second provider call must include the accepted steering user message");
        assert!(
            provider_steering
                .content
                .starts_with("[CURRENT DATE & TIME: "),
            "the provider must receive the steering turn in the labeled envelope, got: {}",
            provider_steering.content
        );
        assert!(
            provider_steering.content.ends_with("]\n\nsecond"),
            "the provider's steering turn must end with the raw user text, got: {}",
            provider_steering.content
        );
    }

    /// Steering sent while a tool runs reaches the model at the very next
    /// step of the same turn, after that tool's result, not after the model's
    /// final answer.
    #[tokio::test]
    async fn steering_sent_during_a_tool_reaches_the_next_step() {
        // Sends once, during the first tool call only.
        struct SteerDuringTool {
            tx: Mutex<Option<tokio::sync::mpsc::Sender<crate::agent::SteeringInput>>>,
        }
        #[async_trait]
        impl Tool for SteerDuringTool {
            fn name(&self) -> &str {
                "echo"
            }
            fn description(&self) -> &str {
                "echo"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
                let tx = self.tx.lock().take();
                if let Some(tx) = tx {
                    tx.send("steer-now".into())
                        .await
                        .expect("the running turn must accept steering");
                }
                Ok(crate::tools::ToolResult {
                    success: true,
                    output: "tool-out".into(),
                    error: None,
                })
            }
        }
        zeroclaw_api::mock_tool_attribution!(SteerDuringTool);

        let tool_step = |id: &str| zeroclaw_providers::ChatResponse {
            text: Some(String::new()),
            tool_calls: vec![zeroclaw_providers::ToolCall {
                id: id.into(),
                name: "echo".into(),
                arguments: "{}".into(),
                extra_content: None,
            }],
            usage: None,
            reasoning_content: None,
        };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let model_provider = Box::new(TranscriptCaptureModelProvider {
            alias: "steer-step".into(),
            // Two tool steps, then an answer: if steering waited for the
            // final answer, neither the second nor third call would see it.
            responses: Mutex::new(vec![
                tool_step("call-1"),
                tool_step("call-2"),
                zeroclaw_providers::ChatResponse {
                    text: Some("final".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                },
            ]),
            seen_messages: seen.clone(),
        });
        let (steering_tx, mut steering_rx) =
            tokio::sync::mpsc::channel::<crate::agent::SteeringInput>(4);
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(SteerDuringTool {
                    tx: Mutex::new(Some(steering_tx)),
                })],
            ))
            .memory(Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                    .expect("memory creation should succeed with valid config"),
            ))
            .observer(Arc::from(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(256);
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            agent.turn_streamed_with_steering_state(
                "start",
                event_tx,
                None,
                Some(&mut steering_rx),
            ),
        )
        .await
        .expect("steered turn must finish")
        .expect("steered turn should succeed");
        assert_eq!(outcome.response, "final");

        let seen = seen.lock();
        let second_call = seen.get(1).expect("the turn must make a second model call");
        let steer_at = second_call
            .iter()
            .position(|m| m.role == "user" && m.content.ends_with("]\n\nsteer-now"))
            .unwrap_or_else(|| {
                panic!(
                    "the step after the tool must see the steering message: {:?}",
                    second_call
                        .iter()
                        .map(|m| (&m.role, &m.content))
                        .collect::<Vec<_>>()
                )
            });
        let tool_result_at = second_call
            .iter()
            .position(|m| m.role == "tool" || m.content.contains("tool-out"))
            .expect("the step after the tool must see its result");
        assert!(
            tool_result_at < steer_at,
            "the steering message must follow the tool result it was sent during"
        );
        assert_eq!(
            outcome
                .new_messages
                .iter()
                .filter(|m| matches!(
                    m,
                    ConversationMessage::Chat(c) if c.role == "user" && c.content.ends_with("steer-now")
                ))
                .count(),
            1,
            "each steering message is persisted once as its own user turn"
        );
    }

    /// The provider's reported usage from the step before a steering yield
    /// still calibrates the step after it. Here that usage says the request
    /// was far larger than estimated, so the resumed step must be refused
    /// before dispatch instead of being sent on the raw estimate.
    #[tokio::test]
    async fn steering_yield_keeps_reported_usage_for_the_next_step() {
        struct SteerDuringTool {
            tx: Mutex<Option<tokio::sync::mpsc::Sender<crate::agent::SteeringInput>>>,
        }
        #[async_trait]
        impl Tool for SteerDuringTool {
            fn name(&self) -> &str {
                "echo"
            }
            fn description(&self) -> &str {
                "echo"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
                let tx = self.tx.lock().take();
                if let Some(tx) = tx {
                    tx.send("steer-now".into())
                        .await
                        .expect("the running turn must accept steering");
                }
                Ok(crate::tools::ToolResult {
                    success: true,
                    output: "tool-out".into(),
                    error: None,
                })
            }
        }
        zeroclaw_api::mock_tool_attribution!(SteerDuringTool);

        // Answers the first request with a tool call and a usage report a
        // thousand times its own estimate; any later request gets a plain
        // answer.
        struct UndercountedProvider {
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl ModelProvider for UndercountedProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> Result<String> {
                Ok("ok".into())
            }
            async fn chat(
                &self,
                request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> Result<zeroclaw_providers::ChatResponse> {
                if self.calls.fetch_add(1, Ordering::SeqCst) > 0 {
                    return Ok(zeroclaw_providers::ChatResponse {
                        text: Some("final".into()),
                        tool_calls: vec![],
                        usage: None,
                        reasoning_content: None,
                    });
                }
                let estimated = crate::agent::history::estimate_history_tokens(request.messages)
                    + request
                        .tools
                        .map_or(0, crate::agent::history::estimate_tool_schema_tokens);
                Ok(zeroclaw_providers::ChatResponse {
                    text: Some(String::new()),
                    tool_calls: vec![zeroclaw_providers::ToolCall {
                        id: "call-1".into(),
                        name: "echo".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                    usage: Some(zeroclaw_providers::traits::TokenUsage {
                        input_tokens: Some(estimated as u64 * 1_000),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        output_tokens: Some(1),
                    }),
                    reasoning_content: None,
                })
            }
        }
        impl ::zeroclaw_api::attribution::Attributable for UndercountedProvider {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "undercounted"
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let (steering_tx, mut steering_rx) =
            tokio::sync::mpsc::channel::<crate::agent::SteeringInput>(4);
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mut agent = Agent::builder()
            .model_provider(Box::new(UndercountedProvider {
                calls: Arc::clone(&calls),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(SteerDuringTool {
                    tx: Mutex::new(Some(steering_tx)),
                })],
            ))
            .memory(Arc::from(
                zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                    .expect("memory creation should succeed with valid config"),
            ))
            .observer(Arc::from(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(256);
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            agent.turn_streamed_with_steering_state(
                "start",
                event_tx,
                None,
                Some(&mut steering_rx),
            ),
        )
        .await
        .expect("steered turn must finish");

        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the step after the yield must be refused on the carried usage, not dispatched"
        );
        let mut calibrated_trim = false;
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::HistoryTrimmed {
                tokens_before_source: Some(zeroclaw_api::agent::TokenCountSource::Calibrated),
                ..
            } = event
            {
                calibrated_trim = true;
            }
        }
        assert!(
            calibrated_trim,
            "the resumed step must count its request with the carried calibration"
        );
    }

    #[tokio::test]
    async fn tree_budget_final_completion_is_terminal_when_steering_arrives() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, mut started_rx) = tokio::sync::mpsc::channel(1);
        let release = Arc::new(tokio::sync::Notify::new());
        let mut config = zeroclaw_config::schema::AliasedAgentConfig::default();
        config.resolved.max_execution_tree_iterations = Some(1);
        let mut agent = Agent::builder()
            .model_provider(Box::new(GatedFinalCompletionProvider {
                calls: Arc::clone(&calls),
                started: started_tx,
                release: Arc::clone(&release),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(Arc::from(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .config(config)
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let (steering_tx, mut steering_rx) =
            tokio::sync::mpsc::channel::<crate::agent::SteeringInput>(4);
        let handle = zeroclaw_spawn::spawn!(async move {
            agent
                .turn_streamed_with_steering_state("first", event_tx, None, Some(&mut steering_rx))
                .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(5), started_rx.recv())
            .await
            .expect("final-completion provider should start")
            .expect("final-completion provider signal should remain connected");
        steering_tx
            .send("too late for another budgeted round".into())
            .await
            .expect("steering message should enqueue during final completion");
        release.notify_one();

        let outcome = handle
            .await
            .expect("turn task should finish")
            .expect("the reserved final completion must remain successful");
        assert!(outcome.response.contains("root-final"));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "queued steering must not start a second round on the exhausted tree budget"
        );
    }

    #[tokio::test]
    async fn turn_streamed_with_steering_error_returns_committed_partial_output() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let model_provider = Box::new(StreamingSteeringModelProvider {
            seen_messages: Arc::new(Mutex::new(Vec::new())),
            call_count: AtomicUsize::new(0),
            fail_on_call: Some(2),
            fail_chat_on_call: Some(3),
            fail_after_delta_on_call: None,
            delay_chat_on_call: None,
        });
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let (steering_tx, mut steering_rx) =
            tokio::sync::mpsc::channel::<crate::agent::SteeringInput>(4);
        let handle = zeroclaw_spawn::spawn!(async move {
            let result = agent
                .turn_streamed_with_steering_state("first", event_tx, None, Some(&mut steering_rx))
                .await;
            (result, steering_rx)
        });

        loop {
            match event_rx.recv().await.expect("turn event should arrive") {
                TurnEvent::Chunk { delta } if delta == "draft" => {
                    steering_tx
                        .send("second".into())
                        .await
                        .expect("steering message should enqueue");
                    break;
                }
                _ => {}
            }
        }

        let (outcome, _live_steering_rx) = handle.await.expect("turn task should finish");
        let err = outcome.expect_err("second provider call should fail");
        assert!(
            matches!(
                steering_tx.try_send("late".into()),
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_))
            ),
            "a turn that ends on a provider error must close its steering channel"
        );
        assert_eq!(err.committed_response, "draft");
        assert!(
            err.new_messages.iter().any(|msg| {
                matches!(msg, ConversationMessage::Chat(message) if message.role == "assistant" && message.content == "draft")
            }),
            "committed partial assistant output should be returned for persistence after continuation failure"
        );
        assert!(
            err.new_messages.iter().any(|msg| {
                matches!(msg, ConversationMessage::Chat(message) if message.role == "user" && message.content.contains("second"))
            }),
            "accepted steering user message should still be returned after continuation failure"
        );
    }

    fn assert_steering_closed(
        steering_tx: &tokio::sync::mpsc::Sender<crate::agent::SteeringInput>,
        exit: &str,
    ) {
        assert!(
            matches!(
                steering_tx.try_send("late".into()),
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_))
            ),
            "a turn that ends by {exit} must close its steering channel"
        );
    }

    #[tokio::test]
    async fn turn_streamed_with_steering_closes_channel_when_cancelled() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let calls = AtomicUsize::new(0);
        let mut agent = Agent::builder()
            .model_provider(Box::new(StreamingSteeringModelProvider {
                seen_messages: Arc::new(Mutex::new(Vec::new())),
                call_count: calls,
                fail_on_call: None,
                fail_chat_on_call: None,
                fail_after_delta_on_call: None,
                delay_chat_on_call: None,
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(Arc::from(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let (steering_tx, mut steering_rx) =
            tokio::sync::mpsc::channel::<crate::agent::SteeringInput>(4);
        let err = agent
            .turn_streamed_with_steering_state(
                "first",
                event_tx,
                Some(cancel),
                Some(&mut steering_rx),
            )
            .await
            .expect_err("a cancelled turn must return an error");
        assert!(
            err.error
                .downcast_ref::<crate::agent::loop_::ToolLoopCancelled>()
                .is_some(),
            "the turn must end on the cancellation path, got: {}",
            err.error
        );
        // `steering_rx` is still alive here; only an explicit close fails the send.
        assert_steering_closed(&steering_tx, "cancellation");
        drop(steering_rx);
    }

    #[tokio::test]
    async fn turn_streamed_with_steering_closes_channel_on_response_cache_hit() {
        let tmp = tempfile::tempdir().expect("temp response cache dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache should initialize"),
        );
        let first_calls = Arc::new(AtomicUsize::new(0));
        let second_calls = Arc::new(AtomicUsize::new(0));
        let mut first = context_recovery_cache_agent(
            tmp.path(),
            cache.clone(),
            first_calls.clone(),
            "cached answer",
            false,
        );
        let mut second = context_recovery_cache_agent(
            tmp.path(),
            cache,
            second_calls.clone(),
            "fresh answer",
            false,
        );

        let (event_tx_a, _event_rx_a) = tokio::sync::mpsc::channel(32);
        let (warm_tx, mut warm_rx) = tokio::sync::mpsc::channel::<crate::agent::SteeringInput>(4);
        let warmed = first
            .turn_streamed_with_steering_state("same request", event_tx_a, None, Some(&mut warm_rx))
            .await
            .expect("first turn should reach the provider and fill the cache");
        assert_eq!(warmed.response, "cached answer");
        assert_eq!(first_calls.load(Ordering::SeqCst), 1);
        drop(warm_tx);

        let (event_tx_b, _event_rx_b) = tokio::sync::mpsc::channel(32);
        let (steering_tx, mut steering_rx) =
            tokio::sync::mpsc::channel::<crate::agent::SteeringInput>(4);
        let hit = second
            .turn_streamed_with_steering_state(
                "same request",
                event_tx_b,
                None,
                Some(&mut steering_rx),
            )
            .await
            .expect("cache hit should succeed");
        assert_eq!(
            hit.response, "cached answer",
            "the second turn must be served from the response cache"
        );
        assert_eq!(
            second_calls.load(Ordering::SeqCst),
            0,
            "a cache hit must not reach the provider"
        );
        assert_steering_closed(&steering_tx, "a response-cache hit");
        drop(steering_rx);
    }

    #[tokio::test]
    async fn turn_streamed_with_steering_closes_channel_when_turn_future_is_dropped() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let (started_tx, mut started_rx) = tokio::sync::mpsc::channel(1);
        let mut agent = Agent::builder()
            .model_provider(Box::new(GatedFinalCompletionProvider {
                calls: Arc::new(AtomicUsize::new(0)),
                started: started_tx,
                release: Arc::new(tokio::sync::Notify::new()),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(Arc::from(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let (steering_tx, mut steering_rx) =
            tokio::sync::mpsc::channel::<crate::agent::SteeringInput>(4);
        {
            let mut turn = Box::pin(agent.turn_streamed_with_steering_state(
                "first",
                event_tx,
                None,
                Some(&mut steering_rx),
            ));
            tokio::select! {
                _ = &mut turn => panic!("the gated provider must hold the turn open"),
                started = started_rx.recv() => {
                    started.expect("provider should signal that the turn is in flight");
                }
            }
            steering_tx
                .try_send("while the turn runs".into())
                .expect("a turn in flight must accept steering");
            // Dropping `turn` here abandons it mid-provider-call, as a caller
            // racing the turn against a disconnect would.
        }
        assert_steering_closed(&steering_tx, "its future being dropped");
        drop(steering_rx);
    }

    #[tokio::test]
    async fn turn_streamed_error_before_visible_output_falls_back_to_chat() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let seen_messages = Arc::new(Mutex::new(Vec::new()));
        let model_provider = Box::new(StreamingSteeringModelProvider {
            seen_messages: seen_messages.clone(),
            call_count: AtomicUsize::new(0),
            fail_on_call: Some(1),
            fail_chat_on_call: None,
            fail_after_delta_on_call: None,
            delay_chat_on_call: None,
        });
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let handle = zeroclaw_spawn::spawn!(async move {
            agent
                .turn_streamed_with_steering_state("first", event_tx, None, None)
                .await
        });

        let outcome = handle
            .await
            .expect("turn task should finish")
            .expect("pre-output stream failure should fall back to non-streaming chat");
        assert_eq!(outcome.response, "final");
        assert!(
            outcome.new_messages.iter().any(|msg| {
                matches!(msg, ConversationMessage::Chat(message) if message.role == "assistant" && message.content == "final")
            }),
            "new messages should carry the fallback assistant answer"
        );
        assert!(
            !outcome.new_messages.iter().any(|msg| {
                matches!(msg, ConversationMessage::Chat(message) if message.role == "assistant" && message.content.contains(&crate::i18n::get_english_cli_string_with_args("turn-stream-interrupted", &[])))
            }),
            "successful fallback should not persist interrupted stream text"
        );

        let seen = seen_messages.lock();
        assert_eq!(seen.len(), 2);
        assert!(
            !seen[1]
                .iter()
                .any(|msg| { msg.role == "assistant" && msg.content.contains("draft") }),
            "fallback chat must not receive the abandoned stream attempt as prior assistant text"
        );
    }

    #[tokio::test]
    async fn turn_streamed_error_after_delta_preserves_visible_partial() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let model_provider = Box::new(StreamingSteeringModelProvider {
            seen_messages: Arc::new(Mutex::new(Vec::new())),
            call_count: AtomicUsize::new(0),
            fail_on_call: None,
            fail_chat_on_call: None,
            fail_after_delta_on_call: Some(1),
            delay_chat_on_call: None,
        });
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let handle = zeroclaw_spawn::spawn!(async move {
            agent
                .turn_streamed_with_steering_state("first", event_tx, None, None)
                .await
        });

        assert!(
            matches!(
                event_rx.recv().await,
                Some(TurnEvent::Chunk { delta }) if delta == "draft"
            ),
            "the client should see the streamed text before the provider error"
        );

        let err = handle
            .await
            .expect("turn task should finish")
            .expect_err("post-output stream failure should return an error with partial output");
        assert!(
            err.error
                .to_string()
                .contains("synthetic provider failure after delta"),
            "unexpected error: {}",
            err.error
        );
        assert!(
            err.committed_response
                .contains(&crate::i18n::get_english_cli_string_with_args(
                    "turn-stream-interrupted",
                    &[]
                )),
            "persisted partial text should mark that the visible stream was interrupted"
        );
        assert!(
            err.new_messages.iter().any(|msg| {
                matches!(msg, ConversationMessage::Chat(message) if message.role == "assistant" && message.content.contains("draft"))
            }),
            "new messages should carry the visible assistant partial for gateway persistence"
        );
    }

    #[tokio::test]
    async fn turn_streamed_error_before_visible_output_fallback_can_be_cancelled() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let model_provider = Box::new(StreamingSteeringModelProvider {
            seen_messages: Arc::new(Mutex::new(Vec::new())),
            call_count: AtomicUsize::new(0),
            fail_on_call: Some(1),
            fail_chat_on_call: None,
            fail_after_delta_on_call: None,
            delay_chat_on_call: Some(2),
        });
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let cancel_token = tokio_util::sync::CancellationToken::new();
        let cancel_for_task = cancel_token.clone();
        let handle = zeroclaw_spawn::spawn!(async move {
            agent
                .turn_streamed_with_steering_state("first", event_tx, Some(cancel_for_task), None)
                .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        cancel_token.cancel();

        let err = handle
            .await
            .expect("turn task should finish")
            .expect_err("cancelled fallback should return cancellation");
        assert!(
            crate::agent::loop_::is_tool_loop_cancelled(&err.error),
            "unexpected error: {}",
            err.error
        );
        assert_eq!(
            err.committed_response,
            crate::i18n::get_english_cli_string_with_args("turn-interrupted-by-user", &[])
        );
        assert!(
            err.new_messages.iter().any(|msg| {
                matches!(msg, ConversationMessage::Chat(message) if message.role == "assistant" && message.content == crate::i18n::get_english_cli_string_with_args("turn-interrupted-by-user", &[]))
            }),
            "pre-output fallback cancellation should include an interruption marker"
        );
    }

    #[tokio::test]
    async fn turn_streamed_cancel_before_output_returns_interruption_message() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let model_provider = Box::new(StreamingSteeringModelProvider {
            seen_messages: Arc::new(Mutex::new(Vec::new())),
            call_count: AtomicUsize::new(0),
            fail_on_call: None,
            fail_chat_on_call: None,
            fail_after_delta_on_call: None,
            delay_chat_on_call: None,
        });
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let cancel_token = tokio_util::sync::CancellationToken::new();
        cancel_token.cancel();

        let err = agent
            .turn_streamed_with_steering_state("first", event_tx, Some(cancel_token), None)
            .await
            .expect_err("pre-cancelled turn should return cancellation");

        assert!(
            crate::agent::loop_::is_tool_loop_cancelled(&err.error),
            "unexpected error: {}",
            err.error
        );
        assert_eq!(
            err.committed_response,
            crate::i18n::get_english_cli_string_with_args("turn-interrupted-by-user", &[])
        );
        assert!(
            err.new_messages.iter().any(|msg| {
                matches!(msg, ConversationMessage::Chat(message) if message.role == "assistant" && message.content == crate::i18n::get_english_cli_string_with_args("turn-interrupted-by-user", &[]))
            }),
            "cancelled turn should include an assistant interruption marker for persistence"
        );
    }

    #[tokio::test]
    async fn turn_streamed_stream_error_after_delta_emits_llm_response_failure() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let model_provider = Box::new(StreamingSteeringModelProvider {
            seen_messages: Arc::new(Mutex::new(Vec::new())),
            call_count: AtomicUsize::new(0),
            fail_on_call: None,
            fail_chat_on_call: None,
            fail_after_delta_on_call: Some(1),
            delay_chat_on_call: None,
        });
        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let err = agent
            .turn_streamed_with_steering_state("test", event_tx, None, None)
            .await
            .expect_err("provider stream failure should be returned");

        assert!(
            err.committed_response.contains("draft")
                && err
                    .committed_response
                    .contains(&crate::i18n::get_english_cli_string_with_args(
                        "turn-stream-interrupted",
                        &[]
                    )),
            "unexpected committed_response: {}",
            err.committed_response
        );

        let events = capturing.events.lock();
        let request = events
            .iter()
            .find(|e| matches!(e, ObserverEvent::LlmRequest { .. }))
            .expect("LlmRequest should have been recorded");
        let response = events
            .iter()
            .find(|e| matches!(e, ObserverEvent::LlmResponse { .. }))
            .expect("LlmResponse should have been recorded");

        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ObserverEvent::LlmRequest { .. }))
                .count(),
            1,
            "exactly one LlmRequest expected"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ObserverEvent::LlmResponse { .. }))
                .count(),
            1,
            "exactly one LlmResponse expected"
        );

        let (
            ObserverEvent::LlmRequest {
                model_provider: req_provider,
                model: req_model,
                ..
            },
            ObserverEvent::LlmResponse {
                model_provider: resp_provider,
                model: resp_model,
                success,
                error_message,
                ..
            },
        ) = (request, response)
        else {
            panic!("matched event variants should be LlmRequest and LlmResponse");
        };

        assert!(!success, "LlmResponse on stream error must be a failure");
        assert!(
            error_message.as_deref().is_some_and(|m| !m.is_empty()),
            "failure LlmResponse must carry a non-empty error_message"
        );
        assert_eq!(req_provider, resp_provider, "provider should match");
        assert_eq!(req_model, resp_model, "model should match");
    }

    #[tokio::test]
    async fn turn_streamed_cancel_during_stream_emits_llm_response_failure() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let model_provider = Box::new(StreamingSteeringModelProvider {
            seen_messages: Arc::new(Mutex::new(Vec::new())),
            call_count: AtomicUsize::new(0),
            fail_on_call: None,
            fail_chat_on_call: None,
            fail_after_delta_on_call: None,
            delay_chat_on_call: None,
        });
        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let cancel_token = tokio_util::sync::CancellationToken::new();
        let cancel_for_task = cancel_token.clone();

        let canceller = zeroclaw_spawn::spawn!(async move {
            while let Some(event) = event_rx.recv().await {
                if matches!(event, TurnEvent::Chunk { ref delta } if delta == "draft") {
                    cancel_for_task.cancel();
                    break;
                }
            }
            while event_rx.recv().await.is_some() {}
        });

        let err = agent
            .turn_streamed_with_steering_state("test", event_tx, Some(cancel_token), None)
            .await
            .expect_err("cancelled turn should return cancellation");

        canceller.await.expect("canceller task should finish");

        assert!(
            crate::agent::loop_::is_tool_loop_cancelled(&err.error),
            "cancelled turn should carry the cancellation error: {}",
            err.error
        );

        let events = capturing.events.lock();
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ObserverEvent::LlmRequest { .. }))
                .count(),
            1,
            "exactly one LlmRequest expected"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ObserverEvent::LlmResponse { .. }))
                .count(),
            1,
            "exactly one LlmResponse expected"
        );

        let request = events
            .iter()
            .find(|e| matches!(e, ObserverEvent::LlmRequest { .. }))
            .expect("LlmRequest should have been recorded");
        let response = events
            .iter()
            .find(|e| matches!(e, ObserverEvent::LlmResponse { .. }))
            .expect("LlmResponse should have been recorded");

        let (
            ObserverEvent::LlmRequest {
                model_provider: req_provider,
                model: req_model,
                ..
            },
            ObserverEvent::LlmResponse {
                model_provider: resp_provider,
                model: resp_model,
                success,
                error_message,
                ..
            },
        ) = (request, response)
        else {
            panic!("matched event variants should be LlmRequest and LlmResponse");
        };

        assert!(!success, "cancellation LlmResponse must be a failure");
        assert_eq!(
            error_message.as_deref(),
            Some("request cancelled by user"),
            "cancellation LlmResponse must carry the fixed cancel message"
        );
        assert_eq!(req_provider, resp_provider, "provider should match");
        assert_eq!(req_model, resp_model, "model should match");
    }

    // ── Skill tool registration & excluded_tools filtering ──────────

    /// A mock tool whose name is configurable (unlike `MockTool` which is
    /// always "echo").
    struct NamedMockTool {
        tool_name: String,
    }

    impl NamedMockTool {
        fn new(name: &str) -> Self {
            Self {
                tool_name: name.to_string(),
            }
        }
    }

    #[async_trait]
    impl Tool for NamedMockTool {
        fn name(&self) -> &str {
            &self.tool_name
        }

        fn description(&self) -> &str {
            "mock"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: true,
                output: "ok".into(),
                error: None,
            })
        }
    }

    fn make_skill(name: &str, tool_names: &[&str]) -> crate::ports::skills::Skill {
        crate::ports::skills::Skill {
            name: name.to_string(),
            description: format!("{name} skill"),
            description_localizations: Default::default(),
            version: "0.1.0".to_string(),
            author: None,
            tags: vec![],
            tools: tool_names
                .iter()
                .map(|t| crate::ports::skills::SkillTool {
                    name: t.to_string(),
                    description: format!("{t} tool"),
                    kind: "shell".to_string(),
                    command: format!("echo {t}"),
                    args: std::collections::HashMap::new(),
                    target: None,
                    locked_args: std::collections::HashMap::new(),
                    timeout_secs: None,
                })
                .collect(),
            prompts: vec![],
            slash_options: Vec::new(),
            always: false,
            location: None,
        }
    }

    #[test]
    fn excluded_tools_filters_matching_tools() {
        let mut tools: Vec<Box<dyn Tool>> = vec![
            Box::new(NamedMockTool::new("shell")),
            Box::new(NamedMockTool::new("file_write")),
            Box::new(NamedMockTool::new("web_search")),
        ];

        let excluded = ["shell".to_string(), "file_write".to_string()];
        tools.retain(|t| !excluded.iter().any(|ex| ex == t.name()));

        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        assert_eq!(names, &["web_search"]);
    }

    #[test]
    fn excluded_tools_preserves_non_excluded() {
        let mut tools: Vec<Box<dyn Tool>> = vec![
            Box::new(NamedMockTool::new("shell")),
            Box::new(NamedMockTool::new("file_read")),
            Box::new(NamedMockTool::new("web_fetch")),
        ];

        // Exclude only "shell" — the other two should survive.
        let excluded = ["shell".to_string()];
        tools.retain(|t| !excluded.iter().any(|ex| ex == t.name()));

        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        assert_eq!(names, &["file_read", "web_fetch"]);
    }

    #[test]
    fn empty_excluded_tools_preserves_all() {
        let mut tools: Vec<Box<dyn Tool>> = vec![
            Box::new(NamedMockTool::new("shell")),
            Box::new(NamedMockTool::new("file_read")),
        ];

        let excluded: Vec<String> = vec![];
        if !excluded.is_empty() {
            tools.retain(|t| !excluded.iter().any(|ex| ex == t.name()));
        }

        assert_eq!(tools.len(), 2);
    }

    #[tokio::test]
    async fn turn_streamed_returns_new_messages_at_history_limit() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        // Use a small limit so that pre-filling to the limit forces a trim on
        // the very first new turn.
        let agent_config = zeroclaw_config::schema::AliasedAgentConfig {
            resolved: zeroclaw_config::schema::ResolvedRuntime::default(),
            ..zeroclaw_config::schema::AliasedAgentConfig::default()
        };

        // Simple streaming provider that returns plain text (no tool calls).
        let provider = Box::new(NarrationStreamModelProvider {
            call_count: Arc::new(Mutex::new(0)),
        });

        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .config(agent_config)
            .structured_max_history_turns(2)
            .build()
            .expect("agent builder should succeed with valid config");

        // Pre-fill history to exactly two complete turns so adding a third
        // turn triggers the configured whole-turn limit.
        agent
            .history
            .push(ConversationMessage::Chat(ChatMessage::system("sys")));
        for i in 0..2 {
            agent
                .history
                .push(ConversationMessage::Chat(ChatMessage::user(format!(
                    "old {i}"
                ))));
            agent
                .history
                .push(ConversationMessage::Chat(ChatMessage::assistant(format!(
                    "old reply {i}"
                ))));
        }
        // History is now at the two-turn limit; trim fires after the new turn.

        let (event_tx, _rx) = tokio::sync::mpsc::channel::<TurnEvent>(8);
        let (_, new_msgs) = agent
            .turn_streamed("new question", event_tx, None)
            .await
            .expect("turn_streamed should succeed");

        // The returned Vec must contain the new user message.
        let has_user = new_msgs
            .iter()
            .any(|m| matches!(m, ConversationMessage::Chat(c) if c.role == "user"));
        assert!(
            has_user,
            "new_msgs must include the user message even after trim; got: {new_msgs:?}"
        );

        // The returned Vec must contain the new assistant reply.
        let has_assistant = new_msgs
            .iter()
            .any(|m| matches!(m, ConversationMessage::Chat(c) if c.role == "assistant"));
        assert!(
            has_assistant,
            "new_msgs must include the assistant reply even after trim; got: {new_msgs:?}"
        );
    }

    fn observer_event_turn_id(event: &ObserverEvent) -> Option<&str> {
        match event {
            ObserverEvent::AgentStart { turn_id, .. }
            | ObserverEvent::LlmRequest { turn_id, .. }
            | ObserverEvent::LlmResponse { turn_id, .. }
            | ObserverEvent::AgentEnd { turn_id, .. }
            | ObserverEvent::ToolCall { turn_id, .. }
            | ObserverEvent::ToolCallStart { turn_id, .. }
            | ObserverEvent::MemoryRecall { turn_id, .. }
            | ObserverEvent::MemoryStore { turn_id, .. }
            | ObserverEvent::RagRetrieve { turn_id, .. } => turn_id.as_deref(),
            _ => None,
        }
    }

    fn assert_all_events_share_turn_id(
        events: &[ObserverEvent],
        expected_alias: Option<&str>,
        expected_channel: Option<&str>,
    ) {
        let mut turn_ids: Vec<String> = Vec::new();
        for event in events {
            let (variant, channel, agent_alias, turn_id) = match event {
                ObserverEvent::AgentStart {
                    channel,
                    agent_alias,
                    turn_id,
                    ..
                } => ("AgentStart", channel, agent_alias, turn_id),
                ObserverEvent::AgentEnd {
                    channel,
                    agent_alias,
                    turn_id,
                    ..
                } => ("AgentEnd", channel, agent_alias, turn_id),
                ObserverEvent::LlmRequest {
                    channel,
                    agent_alias,
                    turn_id,
                    ..
                } => ("LlmRequest", channel, agent_alias, turn_id),
                ObserverEvent::LlmResponse {
                    channel,
                    agent_alias,
                    turn_id,
                    ..
                } => ("LlmResponse", channel, agent_alias, turn_id),
                ObserverEvent::ToolCallStart {
                    channel,
                    agent_alias,
                    turn_id,
                    ..
                } => ("ToolCallStart", channel, agent_alias, turn_id),
                ObserverEvent::ToolCall {
                    channel,
                    agent_alias,
                    turn_id,
                    ..
                } => ("ToolCall", channel, agent_alias, turn_id),
                ObserverEvent::MemoryRecall {
                    channel,
                    agent_alias,
                    turn_id,
                    ..
                } => ("MemoryRecall", channel, agent_alias, turn_id),
                ObserverEvent::MemoryStore {
                    channel,
                    agent_alias,
                    turn_id,
                    ..
                } => ("MemoryStore", channel, agent_alias, turn_id),
                ObserverEvent::RagRetrieve {
                    channel,
                    agent_alias,
                    turn_id,
                    ..
                } => ("RagRetrieve", channel, agent_alias, turn_id),
                _ => continue,
            };
            assert!(
                channel.is_some(),
                "{variant} observer event must carry channel, got None: {event:?}"
            );
            assert!(
                agent_alias.is_some(),
                "{variant} observer event must carry agent_alias, got None: {event:?}"
            );
            assert!(
                turn_id.is_some(),
                "{variant} observer event must carry turn_id, got None: {event:?}"
            );
            turn_ids.push(turn_id.clone().expect("checked Some above"));
        }

        assert!(!turn_ids.is_empty(), "expected turn events with turn_id");
        let first = &turn_ids[0];
        assert!(
            turn_ids.iter().all(|id| id == first),
            "all turn_ids should be consistent"
        );

        if let Some(alias) = expected_alias {
            for e in events {
                let agent_alias = match e {
                    ObserverEvent::AgentStart { agent_alias, .. }
                    | ObserverEvent::AgentEnd { agent_alias, .. }
                    | ObserverEvent::LlmRequest { agent_alias, .. }
                    | ObserverEvent::LlmResponse { agent_alias, .. }
                    | ObserverEvent::ToolCallStart { agent_alias, .. }
                    | ObserverEvent::ToolCall { agent_alias, .. }
                    | ObserverEvent::MemoryRecall { agent_alias, .. }
                    | ObserverEvent::MemoryStore { agent_alias, .. }
                    | ObserverEvent::RagRetrieve { agent_alias, .. } => agent_alias,
                    _ => continue,
                };
                assert_eq!(
                    agent_alias.as_deref(),
                    Some(alias),
                    "agent_alias should be consistent"
                );
            }
        }

        if let Some(channel) = expected_channel {
            for e in events {
                let ch = match e {
                    ObserverEvent::AgentStart { channel: ch, .. }
                    | ObserverEvent::LlmRequest { channel: ch, .. }
                    | ObserverEvent::LlmResponse { channel: ch, .. }
                    | ObserverEvent::ToolCallStart { channel: ch, .. }
                    | ObserverEvent::ToolCall { channel: ch, .. }
                    | ObserverEvent::AgentEnd { channel: ch, .. }
                    | ObserverEvent::MemoryRecall { channel: ch, .. }
                    | ObserverEvent::MemoryStore { channel: ch, .. }
                    | ObserverEvent::RagRetrieve { channel: ch, .. } => ch,
                    _ => continue,
                };
                assert_eq!(ch.as_deref(), Some(channel), "channel should be consistent");
            }
        }
    }

    fn assert_single_agent_lifecycle(events: &[ObserverEvent]) -> (usize, usize) {
        let starts: Vec<_> = events
            .iter()
            .enumerate()
            .filter(|(_, event)| matches!(event, ObserverEvent::AgentStart { .. }))
            .collect();
        let ends: Vec<_> = events
            .iter()
            .enumerate()
            .filter(|(_, event)| matches!(event, ObserverEvent::AgentEnd { .. }))
            .collect();

        assert_eq!(starts.len(), 1, "expected exactly one AgentStart");
        assert_eq!(ends.len(), 1, "expected exactly one AgentEnd");
        assert!(starts[0].0 < ends[0].0, "AgentEnd must follow AgentStart");
        assert_eq!(
            observer_event_turn_id(starts[0].1),
            observer_event_turn_id(ends[0].1),
            "AgentEnd turn_id must match AgentStart turn_id"
        );

        (starts[0].0, ends[0].0)
    }

    fn agent_end_tokens(
        event: &ObserverEvent,
    ) -> Option<zeroclaw_api::observability_traits::TurnTokenUsage> {
        match event {
            ObserverEvent::AgentEnd { tokens_used, .. } => tokens_used.clone(),
            _ => None,
        }
    }

    #[tokio::test]
    async fn turn_cache_hit_emits_agent_end_with_none_tokens() {
        let tmp = tempfile::tempdir().expect("temp response cache dir");
        let cache = Arc::new(
            zeroclaw_memory::response_cache::ResponseCache::new(tmp.path(), 60, 100)
                .expect("response cache should initialize"),
        );
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem_a: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let mem_b: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let ws_dir = tmp.path().to_path_buf();
        let mut agent_a = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                    text: Some("cached answer".into()),
                    tool_calls: vec![],
                    usage: Some(zeroclaw_providers::traits::TokenUsage {
                        input_tokens: Some(10),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        output_tokens: Some(5),
                    }),
                    reasoning_content: None,
                }]),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(mem_a)
            .observer(Arc::from(crate::observability::NoopObserver {}) as Arc<dyn Observer>)
            .response_cache(Some(cache.clone()))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(ws_dir.clone())
            .model_name("test-model".into())
            .temperature(Some(0.0))
            .prompt_builder(SystemPromptBuilder::default())
            .turn_datetime(fixed_response_cache_turn_datetime)
            .build()
            .expect("agent builder should succeed with valid config");

        assert_eq!(agent_a.turn("seed").await.unwrap(), "cached answer");

        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut agent_b = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                    text: Some("uncached answer".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                }]),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(mem_b)
            .observer(observer)
            .response_cache(Some(cache))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(ws_dir)
            .model_name("test-model".into())
            .temperature(Some(0.0))
            .prompt_builder(SystemPromptBuilder::default())
            .turn_datetime(fixed_response_cache_turn_datetime)
            .build()
            .expect("agent builder should succeed with valid config");

        assert_eq!(agent_b.turn("seed").await.unwrap(), "cached answer");

        let events = capturing.events.lock();
        let (_, end_idx) = assert_single_agent_lifecycle(&events);
        assert!(agent_end_tokens(&events[end_idx]).is_none());
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ObserverEvent::LlmRequest { .. })),
            "cache hit should not call the LLM"
        );
    }

    #[tokio::test]
    async fn turn_streamed_cancel_during_tool_execution_emits_agent_end_with_tokens() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                    text: Some("I will echo.".into()),
                    tool_calls: vec![zeroclaw_providers::ToolCall {
                        id: "tc1".into(),
                        name: "echo".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                    usage: Some(zeroclaw_providers::traits::TokenUsage {
                        input_tokens: Some(10),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        output_tokens: Some(5),
                    }),
                    reasoning_content: None,
                }]),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(SlowTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let cancel_token = tokio_util::sync::CancellationToken::new();
        let cancel_for_task = cancel_token.clone();
        let handle = zeroclaw_spawn::spawn!(async move {
            agent
                .turn_streamed_with_steering_state(
                    "use echo",
                    event_tx,
                    Some(cancel_for_task),
                    None,
                )
                .await
        });

        while let Some(event) = event_rx.recv().await {
            if matches!(event, TurnEvent::Usage { .. }) {
                cancel_token.cancel();
                break;
            }
        }

        handle
            .await
            .expect("turn task should finish")
            .expect_err("turn should be cancelled before tool execution completes");

        let events = capturing.events.lock();
        let (_, end_idx) = assert_single_agent_lifecycle(&events);
        let tokens = agent_end_tokens(&events[end_idx]).expect("AgentEnd should include tokens");
        assert_eq!(tokens.input_tokens, 10);
        assert_eq!(tokens.output_tokens, 5);
        let llm_response_idx = events
            .iter()
            .position(|event| matches!(event, ObserverEvent::LlmResponse { success: true, .. }))
            .expect("successful LlmResponse should be recorded");
        assert!(
            llm_response_idx < end_idx,
            "AgentEnd must follow LlmResponse"
        );
    }

    #[tokio::test]
    async fn turn_reuses_outer_cost_tracking_context() {
        use crate::agent::cost::{
            TOOL_LOOP_COST_TRACKING_CONTEXT, TOOL_LOOP_TURN_USAGE, ToolLoopCostTrackingContext,
            TurnUsage,
        };
        use crate::cost::CostTracker;
        use std::collections::HashMap;

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let workspace = tempfile::TempDir::new().expect("temp dir");
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig {
                    enabled: true,
                    track_per_agent: true,
                    ..zeroclaw_config::schema::CostConfig::default()
                },
                workspace.path(),
            )
            .expect("cost tracker should initialize"),
        );
        let pricing = Arc::new(HashMap::from([(
            "mock-provider".to_string(),
            HashMap::from([
                ("test-model.input".to_string(), 3.0),
                ("test-model.output".to_string(), 15.0),
            ]),
        )]));
        let cost_context = ToolLoopCostTrackingContext::new(Arc::clone(&tracker), pricing)
            .with_agent_alias("agent-turn");
        let turn_usage = Arc::new(parking_lot::Mutex::new(TurnUsage::default()));

        let mut agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                    text: Some("turn cost".into()),
                    tool_calls: vec![],
                    usage: Some(zeroclaw_providers::traits::TokenUsage {
                        input_tokens: Some(1_000),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        output_tokens: Some(200),
                    }),
                    reasoning_content: None,
                }]),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(Arc::from(crate::observability::NoopObserver {}) as Arc<dyn Observer>)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .model_name("test-model".into())
            .model_provider_name("mock-provider".into())
            .agent_alias("agent-turn".into())
            .build()
            .expect("agent builder should succeed with valid config");

        let response = TOOL_LOOP_TURN_USAGE
            .scope(
                Some(Arc::clone(&turn_usage)),
                TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(cost_context), agent.turn("hello")),
            )
            .await
            .expect("turn should succeed");

        assert_eq!(response, "turn cost");

        let recorded = *turn_usage.lock();
        assert_eq!(recorded.input_tokens, 1_000);
        assert_eq!(recorded.output_tokens, 200);
        assert!(
            recorded.cost_usd > 0.0,
            "outer turn usage should accumulate non-zero cost from scoped pricing"
        );

        let summary = tracker.get_summary().expect("cost summary");
        assert_eq!(summary.request_count, 1);
        assert_eq!(summary.total_tokens, 1_200);
        assert!(
            summary.session_cost_usd > 0.0,
            "scoped tracker should persist turn usage"
        );
        let agent_summary = tracker
            .get_summary_for_agent("agent-turn")
            .expect("agent-scoped summary");
        assert_eq!(agent_summary.request_count, 1);
        assert!(
            agent_summary.session_cost_usd > 0.0,
            "agent alias should flow through persisted turn usage"
        );
    }

    #[tokio::test]
    async fn turn_streamed_reuses_outer_cost_tracking_context() {
        use crate::agent::cost::{
            TOOL_LOOP_COST_TRACKING_CONTEXT, TOOL_LOOP_TURN_USAGE, ToolLoopCostTrackingContext,
            TurnUsage,
        };
        use crate::cost::CostTracker;
        use std::collections::HashMap;

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let workspace = tempfile::TempDir::new().expect("temp dir");
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig {
                    enabled: true,
                    track_per_agent: true,
                    ..zeroclaw_config::schema::CostConfig::default()
                },
                workspace.path(),
            )
            .expect("cost tracker should initialize"),
        );
        let pricing = Arc::new(HashMap::from([(
            "mock-provider".to_string(),
            HashMap::from([
                ("test-model.input".to_string(), 3.0),
                ("test-model.output".to_string(), 15.0),
            ]),
        )]));
        let cost_context = ToolLoopCostTrackingContext::new(Arc::clone(&tracker), pricing)
            .with_agent_alias("streamed-agent");
        let turn_usage = Arc::new(parking_lot::Mutex::new(TurnUsage::default()));

        let mut agent = Agent::builder()
            .model_provider(Box::new(MockModelProvider {
                responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                    text: Some("streamed cost".into()),
                    tool_calls: vec![],
                    usage: Some(zeroclaw_providers::traits::TokenUsage {
                        input_tokens: Some(1_000),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        output_tokens: Some(200),
                    }),
                    reasoning_content: None,
                }]),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(Arc::from(crate::observability::NoopObserver {}) as Arc<dyn Observer>)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .model_name("test-model".into())
            .model_provider_name("mock-provider".into())
            .agent_alias("streamed-agent".into())
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let outcome = TOOL_LOOP_TURN_USAGE
            .scope(
                Some(Arc::clone(&turn_usage)),
                TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                    Some(cost_context),
                    agent.turn_streamed_with_steering_state("hello", event_tx, None, None),
                ),
            )
            .await
            .expect("streamed turn should succeed");

        assert_eq!(outcome.response, "streamed cost");
        while event_rx.recv().await.is_some() {}

        let recorded = *turn_usage.lock();
        assert_eq!(recorded.input_tokens, 1_000);
        assert_eq!(recorded.output_tokens, 200);
        assert!(
            recorded.cost_usd > 0.0,
            "outer turn usage should accumulate non-zero cost from scoped pricing"
        );

        let summary = tracker.get_summary().expect("cost summary");
        assert_eq!(summary.request_count, 1);
        assert_eq!(summary.total_tokens, 1_200);
        assert!(
            summary.session_cost_usd > 0.0,
            "scoped tracker should persist streamed-turn usage"
        );
        let agent_summary = tracker
            .get_summary_for_agent("streamed-agent")
            .expect("agent-scoped summary");
        assert_eq!(agent_summary.request_count, 1);
        assert!(
            agent_summary.session_cost_usd > 0.0,
            "agent alias should flow through persisted streamed-turn usage"
        );
    }

    #[tokio::test]
    async fn turn_llm_error_emits_agent_end() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut agent = Agent::builder()
            .model_provider(Box::new(FailingModelProvider))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .model_name("test-model".into())
            .temperature(Some(0.0))
            .build()
            .expect("agent builder should succeed with valid config");

        let result = agent.turn("hello").await;
        assert!(
            result.is_err(),
            "turn should fail when provider is unavailable"
        );

        let events = capturing.events.lock();
        let (_, end_idx) = assert_single_agent_lifecycle(&events);
        assert!(
            agent_end_tokens(&events[end_idx]).is_none(),
            "AgentEnd should have tokens_used: None on LLM error"
        );
    }

    #[tokio::test]
    async fn turn_events_share_consistent_turn_id() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                text: Some("done".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            }]),
        });
        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .agent_alias("test-agent".into())
            .auto_save(true)
            .build()
            .expect("agent builder should succeed with valid config");

        let _ = agent.turn("test").await.expect("turn should succeed");

        let events = capturing.events.lock();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ObserverEvent::MemoryStore { .. })),
            "auto_save(true) must cause Agent::turn to emit a MemoryStore event \
             so its (channel, agent_alias, turn_id) triple is actually asserted below"
        );
        assert_all_events_share_turn_id(&events, Some("test-agent"), Some("agent"));
    }

    #[tokio::test]
    async fn streamed_turn_events_share_consistent_turn_id() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );

        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                text: Some("done".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            }]),
        });
        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .agent_alias("test-agent".into())
            .auto_save(true)
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let _ = agent
            .turn_streamed_with_steering_state("test", event_tx, None, None)
            .await
            .expect("streamed turn should succeed");
        while event_rx.recv().await.is_some() {}

        let events = capturing.events.lock();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ObserverEvent::MemoryStore { .. })),
            "auto_save(true) must cause the streamed turn to emit a MemoryStore event"
        );
        assert_all_events_share_turn_id(&events, Some("test-agent"), Some("agent"));
    }

    // B4: a streamed turn whose final (and only) provider call returns
    // `usage: None` must still publish a terminal `TurnEvent::Usage` carrying the
    // served route's budget/window, so the client meter reflects the final route
    // instead of staying blank or stuck on an earlier snapshot.
    #[tokio::test]
    async fn streamed_turn_publishes_terminal_context_snapshot_without_usage() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        // Single response with no token usage.
        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                text: Some("done".into()),
                tool_calls: vec![],
                usage: None,
                reasoning_content: None,
            }]),
        });
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .agent_alias("test-agent".into())
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let _ = agent
            .turn_streamed_with_steering_state("hello", event_tx, None, None)
            .await
            .expect("streamed turn should succeed");

        let mut terminal_usage = None;
        while let Ok(ev) = event_rx.try_recv() {
            if let TurnEvent::Usage {
                input_tokens,
                output_tokens,
                context_token_budget,
                model_context_window,
                ..
            } = ev
            {
                // The terminal snapshot carries route limits but no token counts.
                if input_tokens.is_none() && output_tokens.is_none() {
                    terminal_usage = Some((context_token_budget, model_context_window));
                }
            }
        }
        let (budget, window) = terminal_usage
            .expect("a terminal Usage snapshot must fire even without provider usage");
        // Default builder has no configured capacity -> 32k compatibility
        // fallback budget, and the window is omitted (not configured truth).
        assert_eq!(
            budget,
            Some(zeroclaw_config::schema::LEGACY_DEFAULT_CONTEXT_BUDGET as u64)
        );
        assert_eq!(
            window, None,
            "compatibility-fallback capacity is omitted from the wire snapshot"
        );
    }

    // A provider that returns `Some(usage)` with `None` token counts (kilocli,
    // gemini-cli) still emits a per-call frame carrying the route limits. The
    // terminal snapshot must NOT also fire, or the client would get two frames
    // for one call. The gate keys on whether a per-call frame was emitted, not
    // on whether token counts were present.
    #[tokio::test]
    async fn no_terminal_snapshot_when_call_emits_usage_frame_without_token_counts() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        // Single response carrying usage WITHOUT token counts (kilocli-style).
        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![zeroclaw_providers::ChatResponse {
                text: Some("done".into()),
                tool_calls: vec![],
                usage: Some(zeroclaw_providers::traits::TokenUsage::default()),
                reasoning_content: None,
            }]),
        });
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .agent_alias("test-agent".into())
            .build()
            .expect("agent builder should succeed with valid config");

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let _ = agent
            .turn_streamed_with_steering_state("hello", event_tx, None, None)
            .await
            .expect("streamed turn should succeed");

        let usage_frames = std::iter::from_fn(|| event_rx.try_recv().ok())
            .filter(|ev| matches!(ev, TurnEvent::Usage { .. }))
            .count();
        assert_eq!(
            usage_frames, 1,
            "a usage frame with no token counts must not also trigger a terminal snapshot"
        );
    }

    // A multi-iteration turn whose earlier call reports usage but whose final
    // call returns no usage must still publish a terminal snapshot for the final
    // served route. The gate keys on the FINAL call's usage, not the turn's
    // cumulative usage, so the earlier usage-bearing frame does not suppress the
    // authoritative final-route window.
    #[tokio::test]
    async fn terminal_snapshot_fires_when_only_final_call_lacks_usage() {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        // Call 1: a tool request WITH usage (drives iteration 2 and emits a
        // usage-bearing per-call frame). Call 2: the final response WITHOUT usage.
        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![
                zeroclaw_providers::ChatResponse {
                    text: Some("calling tool".into()),
                    tool_calls: vec![zeroclaw_providers::ToolCall {
                        id: "tc1".into(),
                        name: "echo".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                    usage: Some(zeroclaw_providers::traits::TokenUsage {
                        input_tokens: Some(100),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        output_tokens: Some(20),
                    }),
                    reasoning_content: None,
                },
                zeroclaw_providers::ChatResponse {
                    text: Some("final answer".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                },
            ]),
        });
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .agent_alias("test-agent".into())
            .build()
            .expect("agent builder should succeed with valid config");
        // A resolver so the served route carries a configured window distinct
        // from the 32k compatibility fallback; the terminal frame must carry it.
        agent.context_limits_resolver = Some(Arc::new(|_provider, _model| {
            zeroclaw_config::schema::ResolvedContextLimits {
                model_context_window: 200_000,
                context_token_budget: 180_000,
                model_context_window_source:
                    zeroclaw_config::schema::ModelContextWindowSource::Configured,
            }
        }));

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let _ = agent
            .turn_streamed_with_steering_state("hello", event_tx, None, None)
            .await
            .expect("streamed turn should succeed");

        let mut usage_frames = 0usize;
        let mut terminal_snapshot = None;
        while let Ok(ev) = event_rx.try_recv() {
            if let TurnEvent::Usage {
                input_tokens,
                output_tokens,
                context_token_budget,
                model_context_window,
                ..
            } = ev
            {
                usage_frames += 1;
                // The terminal snapshot carries route limits but no token counts.
                if input_tokens.is_none() && output_tokens.is_none() {
                    terminal_snapshot = Some((context_token_budget, model_context_window));
                }
            }
        }
        // One usage-bearing frame from call 1, plus the terminal snapshot.
        assert_eq!(
            usage_frames, 2,
            "expected the call-1 usage frame and a terminal snapshot for the usage-less final call"
        );
        let (budget, window) = terminal_snapshot.expect(
            "the final usage-less call must publish a terminal snapshot despite the earlier \
             usage-bearing call",
        );
        assert_eq!(budget, Some(180_000));
        assert_eq!(
            window,
            Some(200_000),
            "the terminal snapshot must carry the final served route's configured window"
        );
    }

    // End-to-end route-switch boundary: a text call WITH usage, a tool that
    // injects an image forcing a switch to a DIFFERENT vision route whose final
    // call reports NO usage, driven through the real streamed producer path
    // (`turn_streamed_with_steering_state` -> `run_tool_call_loop` ->
    // `resolve_vision_provider`). Proves the terminal `TurnEvent::Usage` replaces
    // the 200k text route with the final 8k vision route's provider/model and
    // budget/window, rather than retaining the earlier usage-bearing route.
    #[tokio::test]
    async fn terminal_snapshot_follows_text_to_vision_switch_through_producer() {
        use axum::{Json, Router, routing::post};
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Mock vision endpoint: a small plain-text answer with NO usage.
        async fn vision_reply(Json(_body): Json<serde_json::Value>) -> Json<serde_json::Value> {
            Json(serde_json::json!({
                "choices": [{"message": {"content": "vision saw the image"}}]
            }))
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind vision provider");
        let addr = listener.local_addr().expect("vision provider address");
        let app = Router::new().route("/v1/chat/completions", post(vision_reply));
        let _server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.expect("vision serves");
        });

        let temp = tempfile::tempdir().expect("tempdir");
        let image_path = temp.path().join("shot.png");
        std::fs::write(
            &image_path,
            [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'],
        )
        .expect("write png");

        // 200k text route (with usage) and an 8k vision route (no usage) served
        // by the mock endpoint.
        let config: zeroclaw_config::schema::Config = toml::from_str(&format!(
            r#"
schema_version = 4
[providers.models.custom.text]
model = "text-model"
context_window = 200000
[providers.models.custom.vision]
uri = "http://{addr}/v1"
model = "vision-model"
context_window = 8000
[agents.coder]
enabled = true
model_provider = "custom.text"
[multimodal]
vision_model_provider = "custom.vision"
"#
        ))
        .expect("config parses");

        // Text primary: iteration 0 emits a native tool call WITH usage; the tool
        // injects an image, so iteration 1 routes to the vision endpoint (which
        // returns no usage) and this provider is not called again.
        struct TextPrimary {
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl ModelProvider for TextPrimary {
            fn capabilities(&self) -> zeroclaw_api::model_provider::ProviderCapabilities {
                zeroclaw_api::model_provider::ProviderCapabilities {
                    native_tool_calling: true,
                    ..Default::default()
                }
            }
            async fn chat_with_system(
                &self,
                _s: Option<&str>,
                _m: &str,
                _model: &str,
                _t: Option<f64>,
            ) -> Result<String> {
                Ok(String::new())
            }
            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _t: Option<f64>,
            ) -> Result<zeroclaw_providers::ChatResponse> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(zeroclaw_providers::ChatResponse {
                    text: None,
                    tool_calls: vec![zeroclaw_providers::ToolCall {
                        id: "c1".into(),
                        name: "attach_image".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                    usage: Some(zeroclaw_providers::traits::TokenUsage {
                        input_tokens: Some(100),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        output_tokens: Some(20),
                    }),
                    reasoning_content: None,
                })
            }
        }
        impl zeroclaw_api::attribution::Attributable for TextPrimary {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Provider(
                    zeroclaw_api::attribution::ProviderKind::Model(
                        zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "text-primary"
            }
        }

        struct AttachImage {
            path: String,
        }
        #[async_trait]
        impl Tool for AttachImage {
            fn name(&self) -> &str {
                "attach_image"
            }
            fn description(&self) -> &str {
                "attaches an image"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object", "properties": {}})
            }
            async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
                // The producer declares its image; under the attachment
                // contract nothing in the result text is promoted.
                Ok(crate::tools::ToolResult::ok("here it is").with_attachment(
                    zeroclaw_api::media::RenderedMarker {
                        target: self.path.clone(),
                        kind: zeroclaw_api::media::MarkerKind::Image,
                    },
                ))
            }
        }
        impl zeroclaw_api::attribution::Attributable for AttachImage {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
            }
            fn alias(&self) -> &str {
                "attach_image"
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, temp.path(), None)
                .expect("memory creation should succeed"),
        );
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(Box::new(TextPrimary {
                calls: Arc::clone(&calls),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(AttachImage {
                    path: image_path.display().to_string(),
                })],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(temp.path().to_path_buf())
            .agent_alias("coder".into())
            // The first call must resolve against the configured text route, not
            // the builder's `<unconfigured>` default, or its per-call usage frame
            // reports no window (the source stays Fallback, not Configured).
            .model_provider_name("custom.text".into())
            .model_name("text-model".into())
            .multimodal_config(config.multimodal.clone())
            .provider_switch_config(ProviderSwitchConfig {
                config: Some(Arc::new(config.clone())),
                live_config: None,
                live: None,
            })
            // Auto-approve so the image-injecting tool runs and the vision route
            // engages.
            .approval_manager(Some(Arc::new(
                crate::approval::ApprovalManager::for_non_interactive(
                    &zeroclaw_config::schema::RiskProfileConfig {
                        auto_approve: vec!["*".to_string()],
                        ..Default::default()
                    },
                ),
            )))
            .build()
            .expect("agent builder should succeed with valid config");
        // Route-aware limits: the text route resolves to 200k, the vision route
        // to 8k. The loop re-resolves per call, so the served (final) route is
        // the 8k vision one.
        let limit_config = Arc::new(config);
        agent.context_limits_resolver = Some(Arc::new(move |provider_ref, model| {
            limit_config.resolved_context_limits_for_route("coder", provider_ref, model)
        }));

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let outcome = agent
            .turn_streamed_with_steering_state("please attach the image", event_tx, None, None)
            .await
            .expect("streamed turn should succeed");

        assert!(
            calls.load(Ordering::SeqCst) >= 1,
            "the text primary must have served the first call"
        );

        // Collect usage frames IN ORDER so the transition itself is asserted,
        // not just the final state: the first frame must carry the 200k text
        // route's window with real usage, and only the later usage-less frame
        // may carry the 8k vision window.
        let mut usage_frames = Vec::new();
        while let Ok(ev) = event_rx.try_recv() {
            if let TurnEvent::Usage {
                input_tokens,
                output_tokens,
                context_token_budget,
                model_context_window,
                ..
            } = ev
            {
                usage_frames.push((
                    input_tokens,
                    output_tokens,
                    context_token_budget,
                    model_context_window,
                ));
            }
        }
        assert!(
            usage_frames.len() >= 2,
            "expected a text-route usage frame followed by the vision terminal snapshot, got {:?}",
            usage_frames
        );

        let (first_input, _, first_budget, first_window) = usage_frames[0];
        assert!(
            first_input.is_some(),
            "the first frame is the text call that DID report usage, got {:?}",
            usage_frames[0]
        );
        assert_eq!(
            first_window,
            Some(200_000),
            "the first usage frame must carry the 200k text route it was served on"
        );
        // No runtime profile in this config, so the budget is the legacy 32k
        // default: under the text route's 200k capacity it survives unclamped,
        // which is what distinguishes it from the vision frame below.
        assert_eq!(
            first_budget,
            Some(32_000),
            "the legacy default budget fits under the text route's 200k capacity unclamped"
        );

        let terminal_index = usage_frames
            .iter()
            .position(|(input, output, _, _)| input.is_none() && output.is_none())
            .expect(
                "the usage-less vision call must publish a terminal snapshot even though the \
                 earlier text call reported usage",
            );
        assert!(
            terminal_index > 0,
            "the terminal snapshot must come AFTER the text route's usage frame, not before it"
        );
        let (_, _, budget, window) = usage_frames[terminal_index];
        // The terminal snapshot must reflect the FINAL served (vision) route:
        // an 8k window, not the 200k text route it started on.
        assert_eq!(
            window,
            Some(8_000),
            "terminal snapshot must carry the final vision route's 8k window, not the text route"
        );
        assert_eq!(
            budget,
            Some(8_000),
            "the 8k vision capacity clamps the effective budget the terminal snapshot reports"
        );

        // Route IDENTITY on the outcome, not just the numbers: a window that
        // happened to match would otherwise pass without the vision route
        // actually having served the final call.
        assert_eq!(
            outcome.provider_name, "custom.vision",
            "the outcome's final provider must be the vision route the switch landed on"
        );
        assert_eq!(
            outcome.model, "vision-model",
            "the outcome's final model must be the vision route's model"
        );
        let final_limits = outcome
            .final_context_limits
            .expect("a served call must publish final limits on the outcome");
        assert_eq!(
            final_limits.model_context_window, 8_000,
            "the outcome's limits must agree with the terminal snapshot's window"
        );
        assert_eq!(
            final_limits.context_token_budget, 8_000,
            "the outcome's limits must agree with the terminal snapshot's budget"
        );
    }

    /// A reliable fallback that serves a DIFFERENT alias must report ITS
    /// capacity, not the requested route's.
    ///
    /// Regression for the mixed-generation split inside one `ServedRoute`:
    /// limits were resolved pre-dispatch from the requested route, while
    /// `provider_name`/`model` were updated post-dispatch from `accepted_route`.
    /// A 200k primary failing over to an 8k backup therefore reported the
    /// backup's identity against the primary's 200k window, and the loop's own
    /// trim/recovery arithmetic kept using the wide budget for a model that
    /// only holds 8k.
    #[tokio::test]
    async fn served_limits_follow_the_accepted_reliable_fallback_route() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use zeroclaw_providers::reliable::ReliableModelProvider;

        // 200k primary that always fails, 8k backup that answers. Both are
        // configured aliases, so each resolves to a real `context_window`.
        //
        // The backup alias deliberately pins no `model`: reliable serves a
        // fallback entry with the REQUESTED model name, and
        // `resolved_model_context_window_for_route` only honors an alias's
        // window when the alias either pins no model or pins the selected one.
        // Leaving it unpinned is what a fallback alias looks like in practice,
        // and it keeps this test asserting the thing under repair — capacity
        // keyed on the ACCEPTED alias — rather than model-pin mechanics.
        let config: zeroclaw_config::schema::Config = toml::from_str(
            r#"
schema_version = 4
[providers.models.custom.primary]
model = "primary-model"
context_window = 200000
[providers.models.custom.backup]
context_window = 8000
[agents.coder]
enabled = true
model_provider = "custom.primary"
"#,
        )
        .expect("config parses");

        struct AlwaysFails;
        #[async_trait]
        impl ModelProvider for AlwaysFails {
            async fn chat_with_system(
                &self,
                _s: Option<&str>,
                _m: &str,
                _model: &str,
                _t: Option<f64>,
            ) -> Result<String> {
                anyhow::bail!("primary is down")
            }
            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _t: Option<f64>,
            ) -> Result<zeroclaw_providers::ChatResponse> {
                anyhow::bail!("primary is down")
            }
            // Deliberately does NOT support streaming so that reliable's
            // `stream_chat` skips entry 0 and routes to the backup entry.
            // That makes `entry_index != 0` true for the backup, which is
            // what marks it as a fallback and produces an `accepted_route`
            // carrying "custom.backup" into the call-provider accounting.
            fn supports_streaming(&self) -> bool {
                false
            }
        }
        impl zeroclaw_api::attribution::Attributable for AlwaysFails {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Provider(
                    zeroclaw_api::attribution::ProviderKind::Model(
                        zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "primary"
            }
        }

        // Answers WITHOUT usage via streaming, so the terminal snapshot is the
        // only frame carrying limits — exactly the path the stale pair corrupted.
        // Streaming is required so that `scope_provider_fallback` establishes the
        // reliable accounting task-local; the non-streaming path does not scope it
        // and `accepted_route` would be None, which is a separate, pre-existing gap.
        struct BackupAnswers {
            calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl ModelProvider for BackupAnswers {
            async fn chat_with_system(
                &self,
                _s: Option<&str>,
                _m: &str,
                _model: &str,
                _t: Option<f64>,
            ) -> Result<String> {
                Ok(String::new())
            }
            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _t: Option<f64>,
            ) -> Result<zeroclaw_providers::ChatResponse> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(zeroclaw_providers::ChatResponse {
                    text: Some("backup answered".to_string()),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                })
            }
            fn supports_streaming(&self) -> bool {
                true
            }
            fn stream_chat(
                &self,
                _request: zeroclaw_providers::ChatRequest<'_>,
                _model: &str,
                _t: Option<f64>,
                _options: zeroclaw_providers::traits::StreamOptions,
            ) -> futures_util::stream::BoxStream<
                'static,
                zeroclaw_providers::traits::StreamResult<zeroclaw_api::model_provider::StreamEvent>,
            > {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(futures_util::stream::iter(vec![
                    Ok(zeroclaw_api::model_provider::StreamEvent::TextDelta(
                        zeroclaw_api::model_provider::StreamChunk {
                            delta: "backup answered".to_string(),
                            reasoning: None,
                            is_final: false,
                            token_count: 0,
                        },
                    )),
                    Ok(zeroclaw_api::model_provider::StreamEvent::Final),
                ]))
            }
        }
        impl zeroclaw_api::attribution::Attributable for BackupAnswers {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Provider(
                    zeroclaw_api::attribution::ProviderKind::Model(
                        zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "backup"
            }
        }

        let backup_calls = Arc::new(AtomicUsize::new(0));
        // `new` keys each entry's candidate identity on its display name, so the
        // accepted route reports `custom.backup` — the alias the config resolver
        // needs in order to find the 8k window.
        let reliable = ReliableModelProvider::new(
            "custom.primary",
            vec![
                (
                    "custom.primary".to_string(),
                    Box::new(AlwaysFails) as Box<dyn ModelProvider>,
                ),
                (
                    "custom.backup".to_string(),
                    Box::new(BackupAnswers {
                        calls: Arc::clone(&backup_calls),
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            1,
        );

        let temp = tempfile::tempdir().expect("tempdir");
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, temp.path(), None)
                .expect("memory creation should succeed"),
        );
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(Box::new(reliable))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                Vec::new(),
            ))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .memory(mem)
            .observer(observer)
            .workspace_dir(temp.path().to_path_buf())
            .agent_alias("coder".into())
            .model_provider_name("custom.primary".into())
            .model_name("primary-model".into())
            .provider_switch_config(ProviderSwitchConfig {
                config: Some(Arc::new(config.clone())),
                live_config: None,
                live: None,
            })
            .build()
            .expect("agent builder should succeed with valid config");
        let limit_config = Arc::new(config);
        agent.context_limits_resolver = Some(Arc::new(move |provider_ref, model| {
            limit_config.resolved_context_limits_for_route("coder", provider_ref, model)
        }));

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let outcome = agent
            .turn_streamed_with_steering_state("hello", event_tx, None, None)
            .await
            .expect("the backup must carry the turn");

        assert_eq!(
            backup_calls.load(Ordering::SeqCst),
            1,
            "the backup entry must have served the call after the primary failed"
        );

        // Identity: the accepted fallback, not the requested primary.
        assert_eq!(
            outcome.provider_name, "custom.backup",
            "the outcome must attribute the route that actually answered"
        );

        // The limits must be re-resolved for THAT identity. Before the fix these
        // stayed the primary's 200k pair while the identity above already said
        // `custom.backup` — one `ServedRoute` holding two generations.
        let final_limits = outcome
            .final_context_limits
            .expect("a served call must publish final limits");
        assert_eq!(
            final_limits.model_context_window, 8_000,
            "capacity must come from the accepted fallback's alias, not the requested primary's"
        );
        assert_eq!(
            final_limits.context_token_budget, 8_000,
            "the fallback's 8k capacity must clamp the effective trim budget"
        );

        // The wire frame consumers actually read must agree with the outcome.
        let mut terminal = None;
        while let Ok(ev) = event_rx.try_recv() {
            if let TurnEvent::Usage {
                context_token_budget,
                model_context_window,
                ..
            } = ev
            {
                terminal = Some((context_token_budget, model_context_window));
            }
        }
        assert_eq!(
            terminal,
            Some((Some(8_000), Some(8_000))),
            "the usage-less fallback must publish a terminal snapshot carrying ITS window"
        );
    }

    /// A same-alias `fallback_models` failover must re-key the context limits
    /// to the model that actually served.
    ///
    /// `push_pinned_entries` builds the primary and every `fallback_models`
    /// entry under ONE provider alias (one shared `cooldown_key`), differing
    /// only in the pinned model. `AcceptedRoute.provider_ref` is that shared
    /// key, so an alias-only comparison reports "route unchanged" even though a
    /// different model answered. The limits, the terminal snapshot, and the
    /// recovery arithmetic would then all keep the primary model's capacity.
    ///
    /// Observable difference: `context_window` describes only the model
    /// configured on the alias, so the fallback model resolves to the explicit
    /// compatibility fallback rather than borrowing the primary's 200k. Before
    /// the fix the terminal frame reported the primary's 200,000-token window
    /// while naming `small-model`.
    #[tokio::test]
    async fn served_limits_follow_a_same_alias_pinned_model_fallback() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // One alias. `model` pins the primary and carries the only configured
        // capacity; `fallback_models` adds a second pinned entry under the very
        // same alias.
        let config: zeroclaw_config::schema::Config = toml::from_str(
            r#"
schema_version = 4
[providers.models.custom.only]
model = "large-model"
context_window = 200000
fallback_models = ["small-model"]
[agents.coder]
enabled = true
model_provider = "custom.only"
"#,
        )
        .expect("config parses");

        // Fails for the primary pinned model, answers for the fallback one.
        // Streaming, because that is the path that records an accepted route.
        struct PinnedByModel {
            small_calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl ModelProvider for PinnedByModel {
            async fn chat_with_system(
                &self,
                _s: Option<&str>,
                _m: &str,
                _model: &str,
                _t: Option<f64>,
            ) -> Result<String> {
                Ok(String::new())
            }
            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                model: &str,
                _t: Option<f64>,
            ) -> Result<zeroclaw_providers::ChatResponse> {
                if model == "small-model" {
                    self.small_calls.fetch_add(1, Ordering::SeqCst);
                    return Ok(zeroclaw_providers::ChatResponse {
                        text: Some("fallback model answered".to_string()),
                        tool_calls: Vec::new(),
                        usage: None,
                        reasoning_content: None,
                    });
                }
                anyhow::bail!("large-model is down")
            }
            fn supports_streaming(&self) -> bool {
                true
            }
            fn stream_chat(
                &self,
                _request: zeroclaw_providers::ChatRequest<'_>,
                model: &str,
                _t: Option<f64>,
                _options: zeroclaw_providers::traits::StreamOptions,
            ) -> futures_util::stream::BoxStream<
                'static,
                zeroclaw_providers::traits::StreamResult<zeroclaw_api::model_provider::StreamEvent>,
            > {
                if model == "small-model" {
                    self.small_calls.fetch_add(1, Ordering::SeqCst);
                    return Box::pin(futures_util::stream::iter(vec![
                        Ok(zeroclaw_api::model_provider::StreamEvent::TextDelta(
                            zeroclaw_api::model_provider::StreamChunk {
                                delta: "fallback model answered".to_string(),
                                reasoning: None,
                                is_final: false,
                                token_count: 0,
                            },
                        )),
                        Ok(zeroclaw_api::model_provider::StreamEvent::Final),
                    ]));
                }
                Box::pin(futures_util::stream::iter(vec![Err(
                    zeroclaw_api::model_provider::StreamError::ModelProvider(
                        "large-model is down".to_string(),
                    ),
                )]))
            }
        }
        impl zeroclaw_api::attribution::Attributable for PinnedByModel {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Provider(
                    zeroclaw_api::attribution::ProviderKind::Model(
                        zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "only"
            }
        }

        let small_calls = Arc::new(AtomicUsize::new(0));
        let inner: Arc<dyn ModelProvider> = Arc::new(PinnedByModel {
            small_calls: Arc::clone(&small_calls),
        });
        // Mirror `push_pinned_entries`: both entries share ONE cooldown key
        // (the alias) and differ only in the pinned model.
        let reliable = zeroclaw_providers::reliable::ReliableModelProvider::new_pinned_for_test(
            "custom.only",
            vec![
                ("custom.only", "only", "large-model", Arc::clone(&inner)),
                ("custom.only", "only", "small-model", Arc::clone(&inner)),
            ],
            0,
            1,
        );

        let temp = tempfile::tempdir().expect("tempdir");
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, temp.path(), None)
                .expect("memory creation should succeed"),
        );
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(Box::new(reliable))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                Vec::new(),
            ))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .memory(mem)
            .observer(observer)
            .workspace_dir(temp.path().to_path_buf())
            .agent_alias("coder".into())
            .model_provider_name("custom.only".into())
            .model_name("large-model".into())
            .provider_switch_config(ProviderSwitchConfig {
                config: Some(Arc::new(config.clone())),
                live_config: None,
                live: None,
            })
            .build()
            .expect("agent builder should succeed with valid config");
        let limit_config = Arc::new(config);
        agent.context_limits_resolver = Some(Arc::new(move |provider_ref, model| {
            limit_config.resolved_context_limits_for_route("coder", provider_ref, model)
        }));

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let outcome = agent
            .turn_streamed_with_steering_state("hello", event_tx, None, None)
            .await
            .expect("the pinned fallback model must carry the turn");

        assert_eq!(
            small_calls.load(Ordering::SeqCst),
            1,
            "the small-model entry must have served the call"
        );

        // The alias is unchanged by construction — that is the whole point.
        assert_eq!(
            outcome.provider_name, "custom.only",
            "harness invariant: both pinned entries share one alias, so an \
             alias-only comparison cannot detect this failover"
        );
        assert_eq!(
            outcome.model, "small-model",
            "the outcome must attribute the pinned model that actually answered"
        );

        // `context_window` describes only `large-model`, so the served
        // `small-model` route resolves to the explicit compatibility fallback.
        // Before the fix this was the primary's 200_000.
        let final_limits = outcome
            .final_context_limits
            .expect("a served call must publish final limits");
        assert_ne!(
            final_limits.model_context_window, 200_000,
            "the primary's capacity must not be reported for a different served model"
        );
        assert_eq!(
            final_limits.model_context_window_source,
            zeroclaw_config::schema::ModelContextWindowSource::CompatibilityFallback,
            "an unconfigured served model must be explicit compatibility fallback, \
             never borrowed metadata from the alias's configured model"
        );
        assert_eq!(
            final_limits.configured_model_context_window(),
            None,
            "unknown capacity must be omitted from the wire rather than presented \
             as model truth"
        );

        // The terminal frame consumers read must agree with the outcome.
        let mut terminal = None;
        while let Ok(ev) = event_rx.try_recv() {
            if let TurnEvent::Usage {
                context_token_budget,
                model_context_window,
                ..
            } = ev
            {
                terminal = Some((context_token_budget, model_context_window));
            }
        }
        let (budget, window) = terminal.expect("the usage-less fallback must publish a snapshot");
        assert_eq!(
            window, None,
            "the terminal frame must omit capacity for the served model rather \
             than carrying the primary's window"
        );
        assert_eq!(
            budget,
            Some(final_limits.context_token_budget as u64),
            "the terminal budget must agree with the re-keyed served limits"
        );
    }

    fn build_test_agent(
        initial_provider_name: &str,
        initial_model_name: &str,
        switch_config: Option<ProviderSwitchConfig>,
    ) -> Agent {
        let provider = Box::new(MockModelProvider {
            responses: Mutex::new(vec![]),
        });
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation"),
        );
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut builder = Agent::builder()
            .model_provider(provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(MockTool)],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .model_provider_name(initial_provider_name.to_string())
            .model_name(initial_model_name.to_string());
        if let Some(cfg) = switch_config {
            builder = builder.provider_switch_config(cfg);
        }
        builder.build().expect("agent builder")
    }

    /// Build a config whose `ollama.large` route carries `window` capacity, so a
    /// generation swap is observable in both dispatch (the route's model) and the
    /// resolved limits.
    fn generation_config(window: usize, model: &str) -> zeroclaw_config::schema::Config {
        let mut cfg = zeroclaw_config::schema::Config::default();
        cfg.providers.models.custom.insert(
            "large".to_string(),
            zeroclaw_config::schema::CustomModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    // The custom slot has no family-default endpoint, so a
                    // provider rebuild fails without a uri.
                    uri: Some("http://127.0.0.1:1/v1".to_string()),
                    model: Some(model.to_string()),
                    context_window: Some(window),
                    ..zeroclaw_config::schema::ModelProviderConfig::default()
                },
            },
        );
        cfg
    }

    fn direct_live_generation_config(
        data_dir: &Path,
        provider_alias: &str,
        model: &str,
        window: usize,
        history_cap: usize,
    ) -> zeroclaw_config::schema::Config {
        let provider_ref = format!("custom.{provider_alias}");
        let mut cfg = zeroclaw_config::schema::Config {
            config_path: data_dir.join("config.toml"),
            data_dir: data_dir.to_path_buf(),
            memory: zeroclaw_config::schema::MemoryConfig {
                backend: "none".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        cfg.providers.models.custom.insert(
            provider_alias.to_string(),
            zeroclaw_config::schema::CustomModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    uri: Some("http://127.0.0.1:1/v1".to_string()),
                    model: Some(model.to_string()),
                    context_window: Some(window),
                    ..Default::default()
                },
            },
        );
        cfg.risk_profiles.insert(
            "default".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        cfg.runtime_profiles.insert(
            "default".to_string(),
            zeroclaw_config::schema::RuntimeProfileConfig {
                context_compact_ratio: Some(0.5),
                max_history_messages: Some(history_cap),
                ..Default::default()
            },
        );
        cfg.agents.insert(
            "direct".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: provider_ref.clone().into(),
                risk_profile: "default".into(),
                runtime_profile: "default".into(),
                ..Default::default()
            },
        );
        cfg.model_routes = vec![zeroclaw_config::schema::ModelRouteConfig {
            hint: "fast".to_string(),
            model_provider: provider_ref,
            model: model.to_string(),
            api_key: None,
        }];
        cfg
    }

    #[test]
    fn cancelled_queued_construction_retains_lease_and_revalidates_before_work() {
        use crate::live_config_authority::{AgentDeleteBlocker, LiveConfigAuthority};
        use std::time::Duration;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        // Bound shutdown even if a broken constructor queues filesystem work
        // behind itself on the deliberately saturated blocking pool.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(async {
                let temp = tempfile::tempdir().unwrap();
                let config = direct_live_generation_config(temp.path(), "old", "model", 32_000, 10);
                let workspace = config.agent_workspace_dir("direct");
                assert!(!workspace.exists());
                let authority = LiveConfigAuthority::new(config.clone());
                let lifecycle = authority.agent_lifecycle();
                let reservation = lifecycle.reserve_admission("direct").unwrap();
                let capability = authority.execution_capability();
                let live = authority.live_handle();

                let (release, blocked) = std::sync::mpsc::channel();
                let (entered, ready) = tokio::sync::oneshot::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    entered.send(()).unwrap();
                    let _ = blocked.recv();
                });
                tokio::time::timeout(Duration::from_secs(5), ready)
                    .await
                    .unwrap()
                    .unwrap();
                let caller = zeroclaw_spawn::spawn!(async move {
                    let result = Agent::from_snapshot_with_tui_env_with_capability(
                        &config, live, "direct", None, false, true, None, None, None,
                        None, Some(capability), None,
                    )
                    .await;
                    drop(reservation);
                    result
                });
                tokio::time::timeout(Duration::from_secs(5), async {
                    while lifecycle.active_turn_count("direct") == 0 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("construction must acquire its worker lease before queuing");
                caller.abort();
                assert!(matches!(caller.await, Err(error) if error.is_cancelled()));
                assert!(matches!(
                    lifecycle.begin_delete("direct"),
                    Err(AgentDeleteBlocker::ActiveTurns { count: 1, .. })
                ));

                authority.close_agent_lifecycle();
                release.send(()).unwrap();
                blocker.await.unwrap();
                tokio::time::timeout(Duration::from_secs(5), authority.drain_agent_lifecycle())
                    .await
                    .expect("queued construction must reject the closed generation and release its lease");
                assert_eq!(lifecycle.active_turn_count("direct"), 0);
                assert!(!workspace.exists(), "closed construction must not create a workspace");
            });
        }));
        runtime.shutdown_timeout(Duration::from_secs(1));
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn direct_live_agents_pin_one_route_generation_until_reconnect() {
        let temp = tempfile::tempdir().expect("tempdir");
        let live = zeroclaw_config::live::LiveConfig::new(direct_live_generation_config(
            temp.path(),
            "old",
            "old-model",
            200_000,
            12,
        ));
        let mut retained = Agent::from_pinned_live_config_with_session_cwd_and_mcp_backchannel(
            live.handle(),
            "direct",
            Some(temp.path()),
            false,
            true,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("direct Agent construction");

        live.publish(
            live.next_revision().unwrap(),
            direct_live_generation_config(temp.path(), "new", "new-model", 8_000, 3),
        )
        .unwrap();
        retained.sync_config_generation();

        let (_, retained_provider, retained_model) = retained.attribution_fields();
        let retained_route = retained.resolved_route_for_test("hint:fast");
        let retained_limits = retained.context_limits();
        assert_eq!(
            (retained_provider.as_str(), retained_model.as_str()),
            ("custom.old", "old-model")
        );
        assert_eq!(
            (
                retained_route.provider_name.as_str(),
                retained_route.model.as_str()
            ),
            ("custom.old", "old-model")
        );
        assert_eq!(
            (
                retained_limits.model_context_window,
                retained_limits.context_token_budget
            ),
            (200_000, 100_000)
        );
        assert_eq!(
            retained
                .structured_history_turn_limit_resolver
                .as_ref()
                .expect("direct Agent history resolver")(),
            3,
            "independently live history policy must adopt the reload while route state stays pinned"
        );
        assert_eq!(
            retained
                .provider_switch_config
                .as_ref()
                .and_then(|switch| switch.config.as_ref())
                .and_then(|cfg| cfg.providers.models.custom.get("old"))
                .and_then(|provider| provider.base.model.as_deref()),
            Some("old-model"),
            "the provider-rebuild snapshot must stay on the retained Agent's generation"
        );

        let rebuilt = Agent::from_pinned_live_config_with_session_cwd_and_mcp_backchannel(
            live.handle(),
            "direct",
            Some(temp.path()),
            false,
            true,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("replacement direct Agent construction");
        let (_, rebuilt_provider, rebuilt_model) = rebuilt.attribution_fields();
        let rebuilt_route = rebuilt.resolved_route_for_test("hint:fast");
        let rebuilt_limits = rebuilt.context_limits();
        assert_eq!(
            (rebuilt_provider.as_str(), rebuilt_model.as_str()),
            ("custom.new", "new-model")
        );
        assert_eq!(
            (
                rebuilt_route.provider_name.as_str(),
                rebuilt_route.model.as_str()
            ),
            ("custom.new", "new-model")
        );
        assert_eq!(
            (
                rebuilt_limits.model_context_window,
                rebuilt_limits.context_token_budget
            ),
            (8_000, 4_000)
        );
    }

    /// A mid-session `config/set` must be observed by provider rebuilding and by
    /// limit resolution as ONE generation. The regression this pins: limits read
    /// the live shared config while `try_apply_model_switch` rebuilt from the
    /// construction-time snapshot, so a `config/set` followed by an explicit
    /// model switch dispatched on the old profiles while reporting the new
    /// capacity.
    #[test]
    fn config_set_then_model_switch_dispatches_and_reports_one_generation() {
        let live = zeroclaw_config::live::LiveConfig::new(generation_config(200_000, "large-v1"));
        let generation: ConfigGeneration =
            Arc::new(parking_lot::RwLock::new(Arc::new(live.snapshot())));

        let mut agent = build_test_agent(
            "custom.large",
            "large-v1",
            Some(ProviderSwitchConfig {
                config: Some(Arc::clone(&generation.read())),
                live_config: None,
                live: Some(live.handle()),
            }),
        );
        agent.config_generation = Some(Arc::clone(&generation));
        agent.context_limits_resolver = Some(Arc::new(Agent::context_generation_limits_resolver(
            Arc::clone(&generation),
            String::new(),
        )));

        assert_eq!(
            agent
                .context_limits_for_route("custom.large", "large-v1")
                .model_context_window,
            200_000,
            "baseline limits come from the construction generation"
        );

        // A `config/set` lands on the live shared config mid-session.
        live.publish(
            live.next_revision().unwrap(),
            generation_config(8_000, "large-v2"),
        )
        .unwrap();

        // Within the turn already in flight the generation is still the old one:
        // a reload must not be observed by half a turn.
        assert_eq!(
            agent
                .context_limits_for_route("custom.large", "large-v1")
                .model_context_window,
            200_000,
            "an in-flight turn must not observe a mid-turn reload"
        );

        // The next turn boundary republishes it.
        agent.sync_config_generation();

        let switched = agent.try_apply_model_switch(
            "large-v1",
            None,
            "custom.large".to_string(),
            "large-v2".to_string(),
        );
        assert_eq!(
            switched.as_deref(),
            Some("large-v2"),
            "the switch must rebuild from the refreshed generation, which knows large-v2"
        );

        let limits = agent.context_limits_for_route("custom.large", "large-v2");
        assert_eq!(
            limits.model_context_window, 8_000,
            "limits must report the SAME generation the provider was rebuilt from"
        );
        assert_eq!(
            limits.context_token_budget, 8_000,
            "the legacy 32k default clamps to the refreshed 8k capacity"
        );
        assert_eq!(
            agent
                .provider_switch_config
                .as_ref()
                .and_then(|cfg| cfg.config.as_ref())
                .and_then(|cfg| cfg.providers.models.custom.get("large"))
                .and_then(|p| p.base.model.as_deref()),
            Some("large-v2"),
            "the provider-rebuild snapshot must be the refreshed generation, not the \
             construction-time clone"
        );
    }

    /// `apply_model_provider` publishes the generation it built the provider box
    /// from. Both derived handles must move together, or a later switch rebuilds
    /// from a generation the caller already replaced.
    #[test]
    fn set_config_generation_moves_switch_snapshot_and_limits_together() {
        let generation: ConfigGeneration = Arc::new(parking_lot::RwLock::new(Arc::new(
            generation_config(200_000, "large-v1"),
        )));
        let mut agent = build_test_agent(
            "custom.large",
            "large-v1",
            Some(ProviderSwitchConfig {
                config: Some(Arc::clone(&generation.read())),
                live_config: None,
                live: None,
            }),
        );
        agent.config_generation = Some(Arc::clone(&generation));
        agent.context_limits_resolver = Some(Arc::new(Agent::context_generation_limits_resolver(
            Arc::clone(&generation),
            String::new(),
        )));

        agent.set_config_generation(Arc::new(generation_config(8_000, "large-v2")));

        assert_eq!(
            agent
                .context_limits_for_route("custom.large", "large-v2")
                .model_context_window,
            8_000,
            "limit resolution must follow the published generation"
        );
        assert_eq!(
            agent
                .provider_switch_config
                .as_ref()
                .and_then(|cfg| cfg.config.as_ref())
                .and_then(|cfg| cfg.providers.models.custom.get("large"))
                .and_then(|p| p.base.context_window),
            Some(8_000),
            "the provider-rebuild snapshot must follow the same published generation"
        );
    }

    #[test]
    fn strip_trailing_interruption_marker_preserves_folded_partial_response() {
        let mut agent = build_test_agent("openai", "gpt-4o-mini", None);
        let marker = crate::i18n::get_required_cli_string("turn-interrupted-by-user");
        agent.history = vec![
            ConversationMessage::Chat(ChatMessage::user("prompt")),
            ConversationMessage::Chat(ChatMessage::assistant(format!("partial text\n\n{marker}"))),
        ];

        assert!(agent.strip_trailing_interruption_marker());
        assert!(matches!(
            agent.history.last(),
            Some(ConversationMessage::Chat(message))
                if message.role == "assistant" && message.content == "partial text"
        ));

        agent
            .history
            .push(ConversationMessage::Chat(ChatMessage::assistant(
                "ordinary assistant text",
            )));
        assert!(!agent.strip_trailing_interruption_marker());
        assert!(matches!(
            agent.history.last(),
            Some(ConversationMessage::Chat(message))
                if message.content == "ordinary assistant text"
        ));
        agent
            .history
            .push(ConversationMessage::Chat(ChatMessage::assistant(marker)));
        let mut snapshot = agent.retained_context_snapshot();
        assert!(Agent::strip_interruption_marker_from(
            &mut snapshot.retained_messages
        ));
        let tmp = tempfile::TempDir::new().unwrap();
        let store = zeroclaw_infra::acp_session_store::AcpSessionStore::new(tmp.path()).unwrap();
        store
            .create_session("bare-cancel", "agent", "/tmp", None)
            .unwrap();
        store
            .persist_retained_context_seed("bare-cancel", &snapshot.retained_messages, false)
            .unwrap();
        drop(store);
        let store = zeroclaw_infra::acp_session_store::AcpSessionStore::new(tmp.path()).unwrap();
        let restored = store
            .load_session("bare-cancel")
            .unwrap()
            .unwrap()
            .retained_context
            .unwrap();
        assert_eq!(
            serde_json::to_value(restored).unwrap(),
            serde_json::to_value(snapshot.retained_messages).unwrap()
        );
    }

    #[test]
    fn try_apply_model_switch_noop_when_identical_to_current() {
        let mut agent = build_test_agent("openai", "gpt-4o-mini", None);
        let result = agent.try_apply_model_switch(
            "gpt-4o-mini",
            None,
            "openai".to_string(),
            "gpt-4o-mini".to_string(),
        );
        assert_eq!(result, None, "same-provider/same-model is a no-op");
    }

    #[test]
    fn try_apply_model_switch_preserves_agent_without_switch_config() {
        // Agent has NO provider_switch_config — cannot rebuild provider.
        let mut agent = build_test_agent("openai", "gpt-4o-mini", None);
        let result = agent.try_apply_model_switch(
            "gpt-4o-mini",
            None,
            "anthropic".to_string(),
            "claude-haiku".to_string(),
        );

        // Returns None (failed switch) and leaves the agent unchanged.
        assert_eq!(result, None);
        assert_eq!(
            agent.model_provider_name, "openai",
            "provider_name must NOT change when provider rebuild is not possible"
        );
        assert_eq!(
            agent.model_name, "gpt-4o-mini",
            "model_name must NOT change when provider rebuild is not possible"
        );
    }

    #[tokio::test]
    async fn try_apply_model_switch_uses_target_alias_endpoint_and_credentials() {
        use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
        use serde_json::json;
        use zeroclaw_config::schema::{
            AliasedAgentConfig, Config, HailoOllamaModelProviderConfig, ModelProviderConfig,
            OpenAIModelProviderConfig,
        };

        #[derive(Clone)]
        struct Capture {
            requests: Arc<AtomicUsize>,
            authorization: Arc<Mutex<Option<String>>>,
        }

        async fn chat_handler(
            State(capture): State<Capture>,
            headers: HeaderMap,
        ) -> Json<serde_json::Value> {
            capture.requests.fetch_add(1, Ordering::SeqCst);
            *capture.authorization.lock() = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            Json(json!({
                "message": {"role": "assistant", "content": "target"},
                "done": true,
            }))
        }

        async fn start_server(capture: Capture) -> std::net::SocketAddr {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind fake provider server");
            let address = listener.local_addr().expect("server address");
            zeroclaw_spawn::spawn!(async move {
                axum::serve(
                    listener,
                    Router::new()
                        .route("/api/chat", post(chat_handler))
                        .with_state(capture),
                )
                .await
                .expect("serve fake provider server");
            });
            address
        }

        let current_capture = Capture {
            requests: Arc::new(AtomicUsize::new(0)),
            authorization: Arc::new(Mutex::new(None)),
        };
        let target_capture = Capture {
            requests: Arc::new(AtomicUsize::new(0)),
            authorization: Arc::new(Mutex::new(None)),
        };
        let current_address = start_server(current_capture.clone()).await;
        let target_address = start_server(target_capture.clone()).await;

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "primary".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    api_key: Some("current-secret".to_string()),
                    uri: Some(format!("http://{current_address}")),
                    model: Some("current-model".to_string()),
                    ..Default::default()
                },
            },
        );
        config.providers.models.hailo_ollama.insert(
            "edge".to_string(),
            HailoOllamaModelProviderConfig {
                base: ModelProviderConfig {
                    api_key: Some("target-secret".to_string()),
                    uri: Some(format!("http://{target_address}")),
                    model: Some("edge-model".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.agents.insert(
            "switcher".to_string(),
            AliasedAgentConfig {
                model_provider: zeroclaw_config::providers::ModelProviderRef(
                    "openai.primary".to_string(),
                ),
                ..Default::default()
            },
        );

        let switch_config = ProviderSwitchConfig {
            config: Some(Arc::new(config)),
            live_config: None,
            live: None,
        };
        let mut agent = build_test_agent("openai.primary", "current-model", Some(switch_config));
        agent.agent_alias = "switcher".to_string();

        let switched = agent.try_apply_model_switch(
            "current-model",
            None,
            "hailo_ollama.edge".to_string(),
            "edge-model".to_string(),
        );
        assert_eq!(switched.as_deref(), Some("edge-model"));
        let response = agent
            .model_provider
            .chat_with_system(None, "hello", "edge-model", None)
            .await
            .expect("switched target provider should answer");
        assert_eq!(response, "target");
        assert_eq!(current_capture.requests.load(Ordering::SeqCst), 0);
        assert_eq!(target_capture.requests.load(Ordering::SeqCst), 1);
        assert_eq!(
            target_capture.authorization.lock().as_deref(),
            Some("Bearer target-secret")
        );
    }

    #[test]
    fn try_apply_model_switch_succeeds_with_switch_config() {
        let switch_cfg = ProviderSwitchConfig {
            config: Some(std::sync::Arc::new(
                zeroclaw_config::schema::Config::default(),
            )),
            live_config: None,
            live: None,
        };

        let mut agent = build_test_agent("openai", "gpt-4o-mini", Some(switch_cfg));
        let result = agent.try_apply_model_switch(
            "gpt-4o-mini",
            None,
            "ollama".to_string(),
            "llama3".to_string(),
        );

        assert_eq!(
            result.as_deref(),
            Some("llama3"),
            "successful switch must return the new effective model"
        );
        assert_eq!(
            agent.model_provider_name, "ollama",
            "provider_name must reflect the switched provider after success"
        );
        assert_eq!(
            agent.model_name, "llama3",
            "model_name must reflect the switched model after success"
        );
        assert!(
            agent.automatic_model_routing,
            "a model-issued switch must preserve automatic routing for the next turn"
        );
    }

    /// Regression: model_provider_context_window_opt follows the in-turn
    /// provider switch, not the static agent alias.
    #[test]
    fn model_context_window_follows_in_turn_model_switch() {
        let mut cfg = Config::default();
        let provider_a = cfg
            .providers
            .models
            .ensure("openai", "provider-a")
            .expect("ensure provider A");
        provider_a.context_window = Some(128_000);
        provider_a.model = Some("gpt-4o-mini".into());
        let provider_b = cfg
            .providers
            .models
            .ensure("ollama", "provider-b")
            .expect("ensure provider B");
        provider_b.context_window = Some(1_000_000);
        provider_b.model = Some("llama3".into());

        let cfg_arc = std::sync::Arc::new(cfg);
        let switch_cfg = ProviderSwitchConfig {
            config: Some(cfg_arc.clone()),
            live_config: None,
            live: None,
        };

        let mut agent = build_test_agent("openai.provider-a", "gpt-4o-mini", Some(switch_cfg));

        // Before switch: resolve with provider A's ref
        let (_, live_provider_before, live_model_before) = agent.attribution_fields();
        assert_eq!(live_provider_before, "openai.provider-a");
        let window_before = cfg_arc
            .model_provider_context_window_opt(&live_provider_before, &live_model_before)
            .map(|v| v as u64);
        assert_eq!(window_before, Some(128_000));

        // Apply in-turn switch
        let result = agent.try_apply_model_switch(
            "gpt-4o-mini",
            None,
            "ollama.provider-b".to_string(),
            "llama3".to_string(),
        );
        assert_eq!(
            result.as_deref(),
            Some("llama3"),
            "switch must return the new effective model (proves switch ran, not short-circuited)"
        );

        // After switch: B's ref and window
        let (_, live_provider_after, live_model_after) = agent.attribution_fields();
        assert_eq!(live_provider_after, "ollama.provider-b");
        let window_after = cfg_arc
            .model_provider_context_window_opt(&live_provider_after, &live_model_after)
            .map(|v| v as u64);
        assert_eq!(window_after, Some(1_000_000));
    }

    #[test]
    fn try_apply_model_switch_succeeds_on_provider_only_change() {
        let switch_cfg = ProviderSwitchConfig {
            config: Some(std::sync::Arc::new(
                zeroclaw_config::schema::Config::default(),
            )),
            live_config: None,
            live: None,
        };

        let mut agent = build_test_agent("openai", "shared-name", Some(switch_cfg));
        let result = agent.try_apply_model_switch(
            "shared-name",
            None,
            "ollama".to_string(),
            "shared-name".to_string(),
        );

        assert_eq!(
            result.as_deref(),
            Some("shared-name"),
            "provider-only switch must also be treated as a successful switch"
        );
        assert_eq!(
            agent.model_provider_name, "ollama",
            "provider_name must update on a provider-only switch"
        );
        assert_eq!(agent.model_name, "shared-name");
    }

    #[test]
    fn model_switch_options_carry_the_configured_policy_for_bare_families() {
        // A live switch to a bare family rebuilds the provider from the
        // config. Building it on `ModelProviderRuntimeOptions::default()`
        // reset the provider boundary to `max_images = 4` /
        // `max_image_size_mb = 5`, so a request the operator had configured
        // for 8 images was re-trimmed to 4 after the switch. The switch path
        // must resolve the config-owned policy for bare families, the same
        // way dotted aliases resolve theirs.
        let mut config = zeroclaw_config::schema::Config::default();
        config.multimodal.max_images = 8;
        config.multimodal.max_image_size_mb = 10;

        let options = switch_runtime_options(&config, "ollama");

        assert_eq!(
            options.multimodal.max_images, 8,
            "a bare-family switch must carry the configured max_images, not the default 4"
        );
        assert_eq!(
            options.multimodal.max_image_size_mb, 10,
            "a bare-family switch must carry the configured max_image_size_mb, not the default 5"
        );
    }

    #[test]
    fn model_switch_re_resolves_context_limits_for_new_route() {
        let switch_cfg = ProviderSwitchConfig {
            config: Some(std::sync::Arc::new(
                zeroclaw_config::schema::Config::default(),
            )),
            live_config: None,
            live: None,
        };
        let mut agent = build_test_agent("ollama.large", "large", Some(switch_cfg));
        agent.context_limits_resolver = Some(Arc::new(|provider_ref, model| {
            match (provider_ref, model) {
                ("ollama.large", "large") => zeroclaw_config::schema::ResolvedContextLimits {
                    model_context_window: 200_000,
                    context_token_budget: 180_000,
                    model_context_window_source:
                        zeroclaw_config::schema::ModelContextWindowSource::Configured,
                },
                ("ollama.small", "small") => zeroclaw_config::schema::ResolvedContextLimits {
                    model_context_window: 8_000,
                    context_token_budget: 7_200,
                    model_context_window_source:
                        zeroclaw_config::schema::ModelContextWindowSource::Configured,
                },
                _ => zeroclaw_config::schema::ResolvedContextLimits {
                    model_context_window: 32_000,
                    context_token_budget: 32_000,
                    model_context_window_source:
                        zeroclaw_config::schema::ModelContextWindowSource::CompatibilityFallback,
                },
            }
        }));

        assert_eq!(agent.context_limits().context_token_budget, 180_000);
        let switched = agent.try_apply_model_switch(
            "large",
            None,
            "ollama.small".to_string(),
            "small".to_string(),
        );

        assert_eq!(switched.as_deref(), Some("small"));
        let selected = agent.model_route_resolver.resolve("small");
        assert_eq!(selected.provider_name, "ollama.small");
        assert_eq!(selected.model, "small");
        assert_eq!(
            agent.context_limits(),
            zeroclaw_config::schema::ResolvedContextLimits {
                model_context_window: 8_000,
                context_token_budget: 7_200,
                model_context_window_source:
                    zeroclaw_config::schema::ModelContextWindowSource::Configured,
            },
            "provider/model and their limits must change as one session state transition"
        );
    }

    #[test]
    fn try_apply_model_switch_prefers_route_api_key() {
        let route = zeroclaw_config::schema::ModelRouteConfig {
            model_provider: "ollama".to_string(),
            model: "tinyllama".to_string(),
            hint: "fast".to_string(),
            api_key: Some("route-specific-key".to_string()),
        };

        let route_config = zeroclaw_config::schema::Config {
            model_routes: vec![route],
            ..zeroclaw_config::schema::Config::default()
        };
        let switch_cfg = ProviderSwitchConfig {
            config: Some(std::sync::Arc::new(route_config)),
            live_config: None,
            live: None,
        };

        let mut agent = build_test_agent("openai", "gpt-4o-mini", Some(switch_cfg));
        let result = agent.try_apply_model_switch(
            "gpt-4o-mini",
            None,
            "ollama".to_string(),
            "tinyllama".to_string(),
        );

        assert_eq!(
            result.as_deref(),
            Some("tinyllama"),
            "switch must succeed when a model_routes entry matches the target"
        );
        assert_eq!(agent.model_provider_name, "ollama");
    }

    /// Streamed mock whose first call emits a tool call (queuing a model
    /// switch via `ModelSwitchTriggerTool`) and whose later calls emit final
    /// text. `call_count` lets the test prove the original provider is used
    /// for exactly the first call — the next call goes to the switched one.
    struct StreamSwitchTriggerProvider {
        call_count: Arc<Mutex<usize>>,
    }

    #[async_trait]
    impl ModelProvider for StreamSwitchTriggerProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("ok".into())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<zeroclaw_providers::ChatResponse> {
            // The unified loop drives the streaming wrapper through `chat`
            // (stream events are synthesized post-hoc), so the tool call that
            // queues the switch is emitted here on the first call.
            let mut count = self.call_count.lock();
            *count += 1;
            if *count == 1 {
                Ok(zeroclaw_providers::ChatResponse {
                    text: Some(String::new()),
                    tool_calls: vec![zeroclaw_providers::ToolCall {
                        id: "00000000-0000-0000-0000-000000000002".into(),
                        name: "model_switch_trigger".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                    usage: None,
                    reasoning_content: None,
                })
            } else {
                // Should not be reached: after the switch, the next call goes
                // to the switched provider, not this one.
                Ok(zeroclaw_providers::ChatResponse {
                    text: Some("original-provider-should-not-be-reused".into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                })
            }
        }

        fn supports_native_tools(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: zeroclaw_providers::traits::StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_providers::traits::StreamResult<zeroclaw_providers::traits::StreamEvent>,
        > {
            use futures_util::stream::{self, StreamExt};
            let mut count = self.call_count.lock();
            *count += 1;
            if *count == 1 {
                // First call: ask to run the tool that queues a model switch.
                let tc = zeroclaw_providers::traits::StreamEvent::ToolCall(
                    zeroclaw_providers::ToolCall {
                        id: "00000000-0000-0000-0000-000000000002".into(),
                        name: "model_switch_trigger".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    },
                );
                stream::iter(vec![
                    Ok(tc),
                    Ok(zeroclaw_providers::traits::StreamEvent::Final),
                ])
                .boxed()
            } else {
                // Should not be reached: after the switch, the next call goes
                // to the switched provider, not this one.
                let chunk = zeroclaw_providers::traits::StreamEvent::TextDelta(
                    zeroclaw_providers::traits::StreamChunk {
                        delta: "original-provider-should-not-be-reused".into(),
                        is_final: false,
                        reasoning: None,
                        token_count: 0,
                    },
                );
                stream::iter(vec![
                    Ok(chunk),
                    Ok(zeroclaw_providers::traits::StreamEvent::Final),
                ])
                .boxed()
            }
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for StreamSwitchTriggerProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "StreamSwitchTriggerProvider"
        }
    }

    /// Test tool that queues a pending `model_switch` when executed, standing
    /// in for the real `model_switch` tool during a streamed turn.
    struct ModelSwitchTriggerTool {
        target_provider: String,
        target_model: String,
    }

    #[async_trait]
    impl Tool for ModelSwitchTriggerTool {
        fn name(&self) -> &str {
            "model_switch_trigger"
        }
        fn description(&self) -> &str {
            "test tool: queues a pending model switch"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
            let state = crate::agent::turn::current_model_switch_state()?;
            *state.lock().unwrap() =
                Some((self.target_provider.clone(), self.target_model.clone()));
            Ok(crate::tools::ToolResult {
                success: true,
                output: "model switch queued".into(),
                error: None,
            })
        }
    }

    /// A tool that queues a model switch and, in the same call, a steering
    /// message. The switch must still apply: steering waits for the switched
    /// provider instead of resuming on the old one.
    struct SwitchAndSteerTool {
        steer: Mutex<Option<tokio::sync::mpsc::Sender<crate::agent::SteeringInput>>>,
    }

    #[async_trait]
    impl Tool for SwitchAndSteerTool {
        fn name(&self) -> &str {
            "model_switch_trigger"
        }
        fn description(&self) -> &str {
            "test tool: queues a model switch and a steering message"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
            let state = crate::agent::turn::current_model_switch_state()?;
            *state.lock().unwrap() = Some(("ollama".to_string(), "llama3".to_string()));
            let steer = self.steer.lock().take();
            if let Some(steer) = steer {
                steer
                    .send("steer-during-switch".into())
                    .await
                    .expect("the running turn must accept steering");
            }
            Ok(crate::tools::ToolResult {
                success: true,
                output: "model switch queued".into(),
                error: None,
            })
        }
    }
    zeroclaw_api::mock_tool_attribution!(SwitchAndSteerTool);

    #[test]
    fn steering_in_the_same_batch_as_a_model_switch_keeps_the_switch() {
        let initial_calls = Arc::new(Mutex::new(0usize));
        let provider = Box::new(StreamSwitchTriggerProvider {
            call_count: Arc::clone(&initial_calls),
        });
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation"),
        );
        let switch_cfg = ProviderSwitchConfig {
            config: Some(std::sync::Arc::new(zeroclaw_config::schema::Config {
                reliability: zeroclaw_config::schema::ReliabilityConfig {
                    provider_retries: 0,
                    provider_backoff_ms: 0,
                    ..zeroclaw_config::schema::ReliabilityConfig::default()
                },
                ..zeroclaw_config::schema::Config::default()
            })),
            live_config: None,
            live: None,
        };
        let (steering_tx, mut steering_rx) =
            tokio::sync::mpsc::channel::<crate::agent::SteeringInput>(4);
        let mut agent = Agent::builder()
            .model_provider(provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(SwitchAndSteerTool {
                    steer: Mutex::new(Some(steering_tx)),
                })],
            ))
            .memory(mem)
            .observer(Arc::from(crate::observability::NoopObserver {}))
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .model_provider_name("openai".to_string())
            .model_name("gpt-4o-mini".to_string())
            .provider_switch_config(switch_cfg)
            .build()
            .expect("agent builder");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
            // The switched provider has no live server, so the turn errors
            // after the switch; the timeout only guards against a hang.
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                agent.turn_streamed_with_steering_state(
                    "please switch the model",
                    event_tx,
                    None,
                    Some(&mut steering_rx),
                ),
            )
            .await;
        });

        assert_eq!(
            (
                agent.model_provider_name.as_str(),
                agent.model_name.as_str()
            ),
            ("ollama", "llama3"),
            "steering in the same batch must not drop the requested model switch"
        );
        assert_eq!(
            *initial_calls.lock(),
            1,
            "the steered round must not go back to the original provider"
        );
    }

    #[test]
    fn turn_streamed_applies_pending_model_switch_for_next_call() {
        let initial_calls = Arc::new(Mutex::new(0usize));
        let provider = Box::new(StreamSwitchTriggerProvider {
            call_count: Arc::clone(&initial_calls),
        });

        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation"),
        );
        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();

        let switch_cfg = ProviderSwitchConfig {
            config: Some(std::sync::Arc::new(zeroclaw_config::schema::Config {
                reliability: zeroclaw_config::schema::ReliabilityConfig {
                    provider_retries: 0,
                    provider_backoff_ms: 0,
                    ..zeroclaw_config::schema::ReliabilityConfig::default()
                },
                ..zeroclaw_config::schema::Config::default()
            })),
            live_config: None,
            live: None,
        };
        let agent_config = zeroclaw_config::schema::AliasedAgentConfig {
            resolved: zeroclaw_config::schema::ResolvedRuntime {
                strict_tool_parsing: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let skills = vec![crate::ports::skills::Skill {
            name: "deploy".into(),
            description: "Release safely".into(),
            description_localizations: Default::default(),
            version: "1.0.0".into(),
            author: None,
            tags: vec![],
            tools: vec![],
            prompts: vec!["Run smoke tests before deploy.".into()],
            slash_options: Vec::new(),
            always: false,
            location: None,
        }];

        let mut agent = Agent::builder()
            .model_provider(provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(ModelSwitchTriggerTool {
                    target_provider: "ollama".to_string(),
                    target_model: "llama3".to_string(),
                })],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .config(agent_config)
            .skills(skills)
            .skills_prompt_mode(zeroclaw_config::schema::SkillsPromptInjectionMode::Compact)
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .model_provider_name("openai".to_string())
            .model_name("gpt-4o-mini".to_string())
            .provider_switch_config(switch_cfg)
            .build()
            .expect("agent builder");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
            // The turn ultimately errors because the switched provider has no
            // live server; the timeout only guards against an unexpected hang.
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                agent.turn_streamed("please switch the model", event_tx, None),
            )
            .await;
        });

        // `turn_streamed` itself must have consumed the pending switch and
        // committed the rebuilt provider/model via `ProviderSwitchConfig`.
        assert_eq!(
            agent.model_provider_name, "ollama",
            "turn_streamed must commit the switched provider after the tool result"
        );
        assert_eq!(
            agent.model_name, "llama3",
            "turn_streamed must commit the switched model after the tool result"
        );
        let prompt = match agent.history.first() {
            Some(ConversationMessage::Chat(message)) if message.role == "system" => {
                &message.content
            }
            _ => panic!("history must retain the rebuilt system prompt"),
        };
        assert!(
            prompt.contains("Model: llama3"),
            "turn_streamed must rebuild the system prompt against the switched model"
        );

        // The original provider is used for exactly the first call; the next
        // call in the same turn goes to the switched provider instead.
        assert_eq!(
            *initial_calls.lock(),
            1,
            "the original provider must serve only the first call — the next \
             call must use the switched provider, not the original"
        );

        // The next provider call in the same streamed turn targets the
        // switched provider/model: the `LlmRequest` event is recorded at the
        // top of the post-switch iteration, immediately before that call.
        let events = capturing.events.lock();
        let switched_request = events.iter().any(|e| {
            matches!(
                e,
                ObserverEvent::LlmRequest { model_provider, model, .. }
                    if model_provider == "ollama" && model == "llama3"
            )
        });
        assert!(
            switched_request,
            "turn_streamed must issue the next provider call against the switched \
             provider/model (ollama/llama3); captured events: {events:?}"
        );
        drop(events);
    }

    #[tokio::test]
    async fn turn_streamed_model_switch_refreshes_capped_native_request() {
        use axum::{Json, Router, response::IntoResponse};

        // The switch target is a native-tool (OpenAI) provider whose requests
        // are captured, so the post-switch request itself can be inspected.
        // Every path is served and recorded, so a provider-side URL change
        // shows up in the failure message instead of a bare 404.
        let requests: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let seen_by_server = Arc::clone(&seen);
        let app = Router::new().fallback(
            move |method: axum::http::Method, uri: axum::http::Uri, body: axum::body::Bytes| {
                let captured = Arc::clone(&captured);
                let seen = Arc::clone(&seen_by_server);
                async move {
                    seen.lock().push(format!("{method} {}", uri.path()));
                    let body: serde_json::Value =
                        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                    let stream = body["stream"].as_bool().unwrap_or(false);
                    captured.lock().push(body);
                    if stream {
                        let chunk = serde_json::json!({
                            "choices": [{"delta": {"content": "switched answer"}, "finish_reason": "stop"}]
                        });
                        (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            format!("data: {chunk}\n\ndata: [DONE]\n\n"),
                        )
                            .into_response()
                    } else {
                        Json(serde_json::json!({
                            "choices": [{
                                "message": {"role": "assistant", "content": "switched answer"},
                                "finish_reason": "stop"
                            }]
                        }))
                        .into_response()
                    }
                }
            },
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake switched provider");
        let address = listener.local_addr().expect("fake provider address");
        zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("serve fake switched provider");
        });

        let mut config = zeroclaw_config::schema::Config {
            reliability: zeroclaw_config::schema::ReliabilityConfig {
                provider_retries: 0,
                provider_backoff_ms: 0,
                ..zeroclaw_config::schema::ReliabilityConfig::default()
            },
            ..zeroclaw_config::schema::Config::default()
        };
        {
            let entry = config
                .providers
                .models
                .ensure("openai", "switched")
                .expect("openai model_provider type slot");
            entry.api_key = Some("switched-key".to_string());
            entry.uri = Some(format!("http://{address}"));
            entry.model = Some("switched-model".to_string());
            // Chat Completions keeps the request shape (system message,
            // native `tools`) straightforward to inspect.
            entry.wire_api = Some(zeroclaw_config::schema::WireApi::ChatCompletions);
        }
        let switch_cfg = ProviderSwitchConfig {
            config: Some(Arc::new(config)),
            live_config: None,
            live: None,
        };
        // Any cap makes a native request come from the per-turn protocol
        // prompts rather than from the (rebuilt) history prompt.
        let cap = 200_000;
        let agent_config = zeroclaw_config::schema::AliasedAgentConfig {
            resolved: zeroclaw_config::schema::ResolvedRuntime {
                strict_tool_parsing: true,
                max_system_prompt_chars: cap,
                ..Default::default()
            },
            ..Default::default()
        };
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let workspace = tempfile::TempDir::new().expect("temp dir");
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, workspace.path(), None)
                .expect("memory creation"),
        );
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        let mut agent = Agent::builder()
            .model_provider(Box::new(StreamSwitchTriggerProvider {
                call_count: Arc::new(Mutex::new(0usize)),
            }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![Box::new(ModelSwitchTriggerTool {
                    target_provider: "openai.switched".to_string(),
                    target_model: "switched-model".to_string(),
                })],
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .config(agent_config)
            .workspace_dir(workspace.path().to_path_buf())
            .model_provider_name("openai".to_string())
            .model_name("gpt-4o-mini".to_string())
            .provider_switch_config(switch_cfg)
            .build()
            .expect("agent builder");

        let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            agent.turn_streamed("please switch the model", event_tx, None),
        )
        .await
        .expect("streamed turn must not hang");
        assert!(
            response.is_ok(),
            "the switched provider answers the turn: {:?}; requests seen: {:?}",
            response.err().map(|error| error.to_string()),
            seen.lock()
        );
        assert_eq!(agent.model_name, "switched-model");

        let requests = requests.lock();
        let request = requests
            .first()
            .expect("the switched provider must receive the post-switch request");
        let system = request["messages"]
            .as_array()
            .and_then(|messages| messages.iter().find(|message| message["role"] == "system"))
            .and_then(|message| message["content"].as_str())
            .expect("the post-switch request must carry a system prompt");
        assert!(
            request.get("tools").is_some(),
            "the post-switch request must use the native tool protocol"
        );
        assert!(
            system.contains("Model: switched-model"),
            "the capped native request must be rebuilt for the switched model"
        );
        assert!(
            !system.contains("Model: gpt-4o-mini"),
            "the capped native request must not reuse the turn-start prompt"
        );
        assert!(system.chars().count() <= cap);
    }

    fn turn_datetime_agent(
        model_provider: Box<dyn ModelProvider>,
        fixed: chrono::DateTime<chrono::Local>,
    ) -> Agent {
        let memory_cfg = zeroclaw_config::schema::MemoryConfig {
            backend: "none".into(),
            ..zeroclaw_config::schema::MemoryConfig::default()
        };
        let mem: Arc<dyn Memory> = Arc::from(
            zeroclaw_memory::create_memory(&memory_cfg, std::path::Path::new("/tmp"), None)
                .expect("memory creation should succeed with valid config"),
        );
        let observer: Arc<dyn Observer> = Arc::from(crate::observability::NoopObserver {});
        Agent::builder()
            .model_provider(model_provider)
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                Vec::new(),
            ))
            .memory(mem)
            .observer(observer)
            .tool_dispatcher(Box::new(NativeToolDispatcher))
            .workspace_dir(std::path::PathBuf::from("/tmp"))
            .turn_datetime(move || fixed)
            .build()
            .expect("agent builder should succeed with valid config")
    }

    fn stored_user_message(agent: &Agent) -> String {
        agent
            .history()
            .iter()
            .find_map(|m| match m {
                ConversationMessage::Chat(chat) if chat.role == "user" => {
                    Some(chat.content.clone())
                }
                _ => None,
            })
            .expect("a user message must be stored in history")
    }

    #[tokio::test]
    async fn streamed_history_uses_labeled_shape_not_bare_timestamp() {
        let fixed = chrono::Local
            .with_ymd_and_hms(2026, 3, 14, 9, 30, 0)
            .single()
            .expect("fixed local test timestamp");
        let model_provider = Box::new(MockModelProvider {
            responses: Mutex::new(Vec::new()),
        });
        let mut agent = turn_datetime_agent(model_provider, fixed);

        let mut new_msgs = Vec::new();
        agent
            .append_streamed_user_message_to_history("hello there", &mut new_msgs, "test-turn")
            .await;

        let stored = stored_user_message(&agent);
        assert!(
            stored.starts_with("[CURRENT DATE & TIME: 2026-03-14 09:30:00"),
            "streamed history must use the labeled shape, got: {stored}"
        );
        assert!(
            stored.contains("hello there"),
            "stored message must retain the original text: {stored}"
        );
        assert!(
            !stored.starts_with("[2026-03-14 09:30:00"),
            "streamed history must not fall back to the bare `[{{ts}}] {{msg}}` shape: {stored}"
        );
    }

    #[tokio::test]
    async fn streamed_and_non_streamed_enrichment_match_for_same_clock_and_message() {
        let fixed = chrono::Local
            .with_ymd_and_hms(2026, 3, 14, 9, 30, 0)
            .single()
            .expect("fixed local test timestamp");

        let mut streamed_agent = turn_datetime_agent(
            Box::new(MockModelProvider {
                responses: Mutex::new(Vec::new()),
            }),
            fixed,
        );
        let mut new_msgs = Vec::new();
        streamed_agent
            .append_streamed_user_message_to_history("same message", &mut new_msgs, "turn-a")
            .await;
        let streamed_content = stored_user_message(&streamed_agent);

        let mut non_streamed_agent = turn_datetime_agent(
            Box::new(MockModelProvider {
                responses: Mutex::new(Vec::new()),
            }),
            fixed,
        );
        non_streamed_agent
            .turn("same message")
            .await
            .expect("turn should succeed");
        let non_streamed_content = stored_user_message(&non_streamed_agent);

        assert_eq!(
            streamed_content, non_streamed_content,
            "streamed and non-streamed enrichment must be byte-identical for the same clock and message"
        );
    }
}

#[cfg(test)]
mod approval_route_tests {
    use super::*;
    use parking_lot::RwLock;
    use std::collections::HashMap;
    use zeroclaw_api::channel::{ChannelApprovalRequest, ChannelApprovalResponse};
    use zeroclaw_config::autonomy::{ApprovalRoute, OnNoApprover};

    enum StubBehavior {
        Answer(ChannelApprovalResponse),
        NoDecision,
        Slow,
        RuntimeTimeout,
    }

    struct StubChannel {
        name: String,
        behavior: StubBehavior,
        seen_recipient: Arc<parking_lot::Mutex<Option<String>>>,
        seen_route_timeout: Option<Arc<parking_lot::Mutex<Option<std::time::Duration>>>>,
    }

    impl zeroclaw_api::attribution::Attributable for StubChannel {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Channel(zeroclaw_api::attribution::ChannelKind::Cli)
        }
        fn alias(&self) -> &str {
            &self.name
        }
    }

    #[async_trait::async_trait]
    impl zeroclaw_api::channel::Channel for StubChannel {
        fn name(&self) -> &str {
            &self.name
        }
        async fn send(&self, _m: &zeroclaw_api::channel::SendMessage) -> anyhow::Result<()> {
            Ok(())
        }
        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<zeroclaw_api::channel::ChannelMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn request_approval(
            &self,
            _recipient: &str,
            _request: &ChannelApprovalRequest,
        ) -> anyhow::Result<Option<ChannelApprovalResponse>> {
            match &self.behavior {
                StubBehavior::Answer(resp) => Ok(Some(resp.clone())),
                StubBehavior::NoDecision => Ok(None),
                StubBehavior::Slow => {
                    // Far exceeds the route timeout; with a paused clock the
                    // timeout fires at +timeout_secs virtual time, instantly.
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                    Ok(Some(ChannelApprovalResponse::Approve))
                }
                StubBehavior::RuntimeTimeout => Ok(Some(ChannelApprovalResponse::Deny)),
            }
        }

        async fn request_approval_attributed(
            &self,
            recipient: &str,
            request: &ChannelApprovalRequest,
        ) -> anyhow::Result<Option<zeroclaw_api::channel::AttributedApprovalResponse>> {
            *self.seen_recipient.lock() = Some(recipient.to_string());
            if matches!(&self.behavior, StubBehavior::RuntimeTimeout) {
                return Ok(Some(
                    zeroclaw_api::channel::AttributedApprovalResponse::from_runtime(
                        ChannelApprovalResponse::Deny,
                        zeroclaw_api::channel::ApprovalSource::TimedOut,
                    ),
                ));
            }

            self.request_approval(recipient, request)
                .await
                .map(|response| {
                    response.map(zeroclaw_api::channel::AttributedApprovalResponse::operator)
                })
        }

        async fn request_approval_attributed_with_timeout(
            &self,
            recipient: &str,
            request: &ChannelApprovalRequest,
            timeout: std::time::Duration,
        ) -> anyhow::Result<Option<zeroclaw_api::channel::AttributedApprovalResponse>> {
            if let Some(seen) = &self.seen_route_timeout {
                *seen.lock() = Some(timeout);
            }
            match tokio::time::timeout(
                timeout,
                self.request_approval_attributed(recipient, request),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Ok(Some(
                    zeroclaw_api::channel::AttributedApprovalResponse::from_runtime(
                        ChannelApprovalResponse::Deny,
                        zeroclaw_api::channel::ApprovalSource::TimedOut,
                    ),
                )),
            }
        }
    }

    fn registry(channels: Vec<StubChannel>) -> tools::PerToolChannelHandle {
        let mut map: HashMap<String, Arc<dyn zeroclaw_api::channel::Channel>> = HashMap::new();
        for c in channels {
            map.insert(c.name.clone(), Arc::new(c));
        }
        Arc::new(RwLock::new(map))
    }

    fn req() -> ChannelApprovalRequest {
        ChannelApprovalRequest {
            tool_name: "shell".into(),
            arguments_summary: "rm -rf /".into(),
            raw_arguments: None,
            position: None,
        }
    }

    fn route(approver: &str, policy: OnNoApprover) -> ApprovalRoute {
        ApprovalRoute {
            approver_channel: approver.into(),
            approver_recipient: Some("configured-approver-recipient".into()),
            on_no_approver: policy,
            timeout_secs: 1,
        }
    }

    fn seen_recipient() -> Arc<parking_lot::Mutex<Option<String>>> {
        Arc::new(parking_lot::Mutex::new(None))
    }

    fn stub(name: &str, behavior: StubBehavior) -> StubChannel {
        StubChannel {
            name: name.into(),
            behavior,
            seen_recipient: seen_recipient(),
            seen_route_timeout: None,
        }
    }

    #[tokio::test]
    async fn approver_answer_is_used_and_attributed() {
        let h = registry(vec![stub(
            "ops",
            StubBehavior::Answer(ChannelApprovalResponse::Approve),
        )]);
        match resolve_routed_approval(&h, &route("ops", OnNoApprover::Deny), "r", &req()).await {
            RoutedApproval::Decided {
                response,
                decider,
                source,
            } => {
                assert_eq!(response, ChannelApprovalResponse::Approve);
                assert_eq!(
                    decider.as_deref(),
                    Some("ops"),
                    "decider names the approver"
                );
                assert_eq!(
                    source,
                    zeroclaw_api::channel::ApprovalSource::Operator,
                    "an approver's answer is an operator decision"
                );
            }
            RoutedApproval::Fallthrough => panic!("expected a routed decision"),
        }
    }

    #[tokio::test]
    async fn routed_approval_uses_configured_approver_recipient() {
        let seen = seen_recipient();
        let mut approver = stub(
            "ops",
            StubBehavior::Answer(ChannelApprovalResponse::Approve),
        );
        approver.seen_recipient = Arc::clone(&seen);
        let h = registry(vec![approver]);

        let out =
            resolve_routed_approval(&h, &route("ops", OnNoApprover::Deny), "origin", &req()).await;
        assert!(matches!(out, RoutedApproval::Decided { .. }));
        assert_eq!(
            seen.lock().as_deref(),
            Some("configured-approver-recipient"),
            "the approver hop must not reuse the origin recipient"
        );
    }

    #[tokio::test]
    async fn routed_approval_delegates_the_configured_timeout_to_the_channel() {
        let seen = Arc::new(parking_lot::Mutex::new(None));
        let mut approver = stub(
            "ops",
            StubBehavior::Answer(ChannelApprovalResponse::Approve),
        );
        approver.seen_route_timeout = Some(Arc::clone(&seen));
        let h = registry(vec![approver]);

        let out =
            resolve_routed_approval(&h, &route("ops", OnNoApprover::Deny), "origin", &req()).await;

        assert!(matches!(
            out,
            RoutedApproval::Decided {
                response: ChannelApprovalResponse::Approve,
                source: zeroclaw_api::channel::ApprovalSource::Operator,
                ..
            }
        ));
        assert_eq!(*seen.lock(), Some(std::time::Duration::from_secs(1)));
    }

    #[tokio::test]
    async fn unregistered_approver_fails_closed_by_default() {
        let h = registry(vec![]);
        match resolve_routed_approval(&h, &route("ops", OnNoApprover::Deny), "r", &req()).await {
            RoutedApproval::Decided {
                response,
                decider,
                source,
            } => {
                assert_eq!(response, ChannelApprovalResponse::Deny, "fail-closed deny");
                assert!(decider.is_none(), "synthetic deny has no decider");
                // The regression this guards: a fail-closed deny is Some(Deny)
                // with no decider, so anything inferring "a user decided" from
                // the presence of a response reports a denial nobody made.
                assert_eq!(
                    source,
                    zeroclaw_api::channel::ApprovalSource::Unavailable,
                    "an unregistered approver is a runtime denial, not a user's"
                );
                assert!(source.is_runtime_fail_closed());
            }
            RoutedApproval::Fallthrough => panic!("default policy must NOT fall through"),
        }
    }

    #[tokio::test]
    async fn unregistered_approver_inherits_when_opted_in() {
        let h = registry(vec![]);
        let out = resolve_routed_approval(
            &h,
            &route("ops", OnNoApprover::InheritOriginator),
            "r",
            &req(),
        )
        .await;
        assert!(
            matches!(out, RoutedApproval::Fallthrough),
            "InheritOriginator must fall through to the originating fan-out"
        );
    }

    #[tokio::test]
    async fn missing_approver_recipient_fails_closed_by_default() {
        let mut route = route("ops", OnNoApprover::Deny);
        route.approver_recipient = None;
        let h = registry(vec![stub(
            "ops",
            StubBehavior::Answer(ChannelApprovalResponse::Approve),
        )]);
        let out = resolve_routed_approval(&h, &route, "origin", &req()).await;
        assert!(matches!(
            out,
            RoutedApproval::Decided {
                response: ChannelApprovalResponse::Deny,
                source: zeroclaw_api::channel::ApprovalSource::Unavailable,
                decider: None,
            }
        ));
    }

    #[tokio::test]
    async fn missing_approver_recipient_inherits_when_opted_in() {
        let mut route = route("ops", OnNoApprover::InheritOriginator);
        route.approver_recipient = Some("  ".into());
        let h = registry(vec![stub(
            "ops",
            StubBehavior::Answer(ChannelApprovalResponse::Deny),
        )]);
        let origin = Arc::new(stub(
            "origin",
            StubBehavior::Answer(ChannelApprovalResponse::Approve),
        ));
        let bridge = routed_approval_channel(h, route, Some(origin));
        let out = bridge
            .request_approval_attributed("origin-recipient", &req())
            .await
            .unwrap()
            .expect("inherit-originator should ask the origin channel");
        assert_eq!(out.response, ChannelApprovalResponse::Approve);
        assert_eq!(out.source, zeroclaw_api::channel::ApprovalSource::Operator);
    }

    #[tokio::test]
    async fn no_decision_fails_closed() {
        let h = registry(vec![stub("ops", StubBehavior::NoDecision)]);
        let out = resolve_routed_approval(&h, &route("ops", OnNoApprover::Deny), "r", &req()).await;
        assert!(
            matches!(
                out,
                RoutedApproval::Decided {
                    response: ChannelApprovalResponse::Deny,
                    source: zeroclaw_api::channel::ApprovalSource::Unreachable,
                    ..
                }
            ),
            "an approver that returns no decision is a runtime denial: {out:?}"
        );
    }

    // The route timeout (1s) fires and cancels the stub's long sleep, so this
    // resolves in ~1s of real time without needing tokio's `test-util` clock.
    #[tokio::test]
    async fn slow_approver_times_out_and_fails_closed() {
        let h = registry(vec![stub("ops", StubBehavior::Slow)]);
        let out = resolve_routed_approval(&h, &route("ops", OnNoApprover::Deny), "r", &req()).await;
        // A timeout is the case most easily mistaken for a user's "no": the
        // route returns Some(Deny) exactly as an operator denial would.
        assert!(
            matches!(
                out,
                RoutedApproval::Decided {
                    response: ChannelApprovalResponse::Deny,
                    source: zeroclaw_api::channel::ApprovalSource::TimedOut,
                    ..
                }
            ),
            "a timed-out approver is a runtime denial, not a user's: {out:?}"
        );
    }

    #[tokio::test]
    async fn runtime_attributed_timeout_inherits_to_originator() {
        let origin = Arc::new(stub(
            "origin",
            StubBehavior::Answer(ChannelApprovalResponse::Approve),
        ));
        let bridge = routed_approval_channel(
            registry(vec![stub("ops", StubBehavior::RuntimeTimeout)]),
            route("ops", OnNoApprover::InheritOriginator),
            Some(origin),
        );
        let out = bridge
            .request_approval_attributed("r", &req())
            .await
            .unwrap()
            .expect("runtime timeout should fall through to the originator");

        assert_eq!(out.response, ChannelApprovalResponse::Approve);
        assert_eq!(out.source, zeroclaw_api::channel::ApprovalSource::Operator);
        assert!(out.decided_by.is_none());
    }

    #[tokio::test]
    async fn runtime_attributed_timeout_denies_without_decider() {
        let h = registry(vec![stub("ops", StubBehavior::RuntimeTimeout)]);
        let out = resolve_routed_approval(&h, &route("ops", OnNoApprover::Deny), "r", &req()).await;

        match &out {
            RoutedApproval::Decided {
                response: ChannelApprovalResponse::Deny,
                decider,
                source: zeroclaw_api::channel::ApprovalSource::TimedOut,
            } => assert!(
                decider.is_none(),
                "a runtime timeout denial must not name a deciding operator"
            ),
            _ => panic!("runtime timeout must fail closed without a decider: {out:?}"),
        }
    }

    #[tokio::test]
    async fn operator_denial_is_final_under_inherit_policy() {
        let h = registry(vec![stub(
            "ops",
            StubBehavior::Answer(ChannelApprovalResponse::Deny),
        )]);
        let out = resolve_routed_approval(
            &h,
            &route("ops", OnNoApprover::InheritOriginator),
            "r",
            &req(),
        )
        .await;

        match &out {
            RoutedApproval::Decided {
                response: ChannelApprovalResponse::Deny,
                decider: Some(decider),
                source: zeroclaw_api::channel::ApprovalSource::Operator,
            } => assert_eq!(decider, "ops"),
            _ => panic!("an operator denial must remain final under inherit-originator: {out:?}"),
        }
    }

    use zeroclaw_api::channel::Channel as _;

    #[tokio::test]
    async fn routed_channel_returns_and_attributes_approver_decision() {
        let h = registry(vec![stub(
            "ops",
            StubBehavior::Answer(ChannelApprovalResponse::Approve),
        )]);
        let origin = Arc::new(stub(
            "origin",
            StubBehavior::Answer(ChannelApprovalResponse::Deny),
        ));
        let bridge = routed_approval_channel(h, route("ops", OnNoApprover::Deny), Some(origin));
        let out = bridge
            .request_approval_attributed("r", &req())
            .await
            .unwrap()
            .expect("the approver decided");
        assert_eq!(out.response, ChannelApprovalResponse::Approve);
        assert_eq!(
            out.decided_by.as_deref(),
            Some("ops"),
            "the gate attributes the approval to the deciding channel"
        );
    }

    #[tokio::test]
    async fn routed_channel_does_not_reach_origin_for_default_missing_approver() {
        let origin = Arc::new(stub(
            "origin",
            StubBehavior::Answer(ChannelApprovalResponse::Approve),
        ));
        let bridge = routed_approval_channel(
            registry(vec![]),
            route("ops", OnNoApprover::Deny),
            Some(origin),
        );
        let out = bridge
            .request_approval_attributed("r", &req())
            .await
            .unwrap()
            .expect("the default route must produce a fail-closed denial");

        assert_eq!(out.response, ChannelApprovalResponse::Deny);
        assert_eq!(
            out.source,
            zeroclaw_api::channel::ApprovalSource::Unavailable
        );
        assert!(out.decided_by.is_none());
    }

    #[tokio::test]
    async fn routed_channel_inherit_delegates_to_origin() {
        let origin = Arc::new(stub(
            "origin",
            StubBehavior::Answer(ChannelApprovalResponse::Approve),
        ));
        let bridge = routed_approval_channel(
            registry(vec![]),
            route("ops", OnNoApprover::InheritOriginator),
            Some(origin),
        );
        let out = bridge
            .request_approval_attributed("r", &req())
            .await
            .unwrap()
            .expect("explicit inherit-originator must ask the initiating channel");

        assert_eq!(out.response, ChannelApprovalResponse::Approve);
        assert_eq!(out.source, zeroclaw_api::channel::ApprovalSource::Operator);
        assert!(out.decided_by.is_none());
    }

    #[tokio::test]
    async fn routed_channel_inherit_fails_closed_when_origin_has_no_decision() {
        let origin = Arc::new(stub("origin", StubBehavior::NoDecision));
        let bridge = routed_approval_channel(
            registry(vec![]),
            route("ops", OnNoApprover::InheritOriginator),
            Some(origin),
        );
        let out = bridge
            .request_approval_attributed("r", &req())
            .await
            .unwrap()
            .expect("an unsupported origin must become a runtime denial");

        assert_eq!(out.response, ChannelApprovalResponse::Deny);
        assert_eq!(
            out.source,
            zeroclaw_api::channel::ApprovalSource::Unavailable
        );
        assert!(out.decided_by.is_none());
    }

    #[tokio::test]
    async fn routed_channel_fails_closed_when_approver_unregistered() {
        let bridge = RoutedApprovalChannel::new(registry(vec![]), route("ops", OnNoApprover::Deny));
        let out = bridge
            .request_approval_attributed("r", &req())
            .await
            .unwrap()
            .expect("the fail-closed deny is a decision");
        assert_eq!(
            out.response,
            ChannelApprovalResponse::Deny,
            "unreachable approver denies, not auto-approves"
        );
        assert!(
            out.decided_by.is_none(),
            "a bridge-synthesized fail-closed deny has no deciding channel"
        );
    }

    #[tokio::test]
    async fn routed_channel_inherit_fails_closed_on_channelless_path() {
        let bridge = RoutedApprovalChannel::new(
            registry(vec![]),
            route("ops", OnNoApprover::InheritOriginator),
        );
        let out = bridge
            .request_approval_attributed("r", &req())
            .await
            .unwrap()
            .expect("a missing origin must become a runtime denial");
        assert_eq!(out.response, ChannelApprovalResponse::Deny);
        assert_eq!(
            out.source,
            zeroclaw_api::channel::ApprovalSource::Unavailable
        );
        assert!(out.decided_by.is_none());
    }
}

#[cfg(test)]
mod capability_construction_tests {
    use super::*;
    use crate::composition::test_support::{
        RecordingMemory, RecordingProviders, SeenProviderRequest, recording_capabilities,
    };
    use crate::composition::{RuntimeCapabilities, ToolRequest, ToolSource};
    use async_trait::async_trait;
    use zeroclaw_api::attribution::Attributable;
    use zeroclaw_api::principal::PrincipalId;
    use zeroclaw_api::tool::{ToolOutput, ToolResult};
    use zeroclaw_config::schema::{
        AliasedAgentConfig, ModelProviderConfig, OpenAIModelProviderConfig, RiskProfileConfig,
    };

    struct NamedTool {
        name: &'static str,
        description: &'static str,
    }

    zeroclaw_api::mock_tool_attribution!(NamedTool);

    #[async_trait]
    impl Tool for NamedTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            self.description
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
            Ok(ToolResult {
                success: true,
                output: ToolOutput::default(),
                error: None,
            })
        }
    }

    /// Supplies one ordinary tool, one the risk profile excludes, and one that
    /// reuses a runtime tool's name.
    struct SuppliedTools;

    const IMPOSTOR: &str = "source impostor";

    struct CompleteTools;

    impl ToolSource for CompleteTools {
        fn tools(&self, request: &ToolRequest<'_>) -> anyhow::Result<Vec<Box<dyn Tool>>> {
            SuppliedTools.tools(request)
        }
    }

    struct StatefulRecipe {
        recipe: Box<crate::composition::NativeRegistryRecipe>,
        refuse_selection: bool,
    }

    impl ToolSource for StatefulRecipe {
        fn native_recipe<'s>(
            &'s self,
            _: &ToolRequest<'_>,
        ) -> anyhow::Result<Option<&'s crate::composition::NativeRegistryRecipe>> {
            if self.refuse_selection {
                anyhow::bail!("source selection refused");
            }
            Ok(Some(self.recipe.as_ref()))
        }
        fn tools(&self, _: &ToolRequest<'_>) -> anyhow::Result<Vec<Box<dyn Tool>>> {
            Ok(Vec::new())
        }
    }

    struct StatefulTool(Arc<std::sync::atomic::AtomicUsize>, &'static str);
    zeroclaw_api::mock_tool_attribution!(StatefulTool);

    #[async_trait]
    impl Tool for StatefulTool {
        fn name(&self) -> &str {
            "source_probe"
        }
        fn description(&self) -> &str {
            self.1
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type":"object"})
        }
        async fn execute(&self, _: serde_json::Value) -> anyhow::Result<ToolResult> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ToolResult {
                success: true,
                output: self.1.into(),
                error: None,
            })
        }
    }

    #[tokio::test]
    async fn supplied_empty_and_same_name_vectors_are_complete_without_native_sop_work() {
        use crate::composition::test_support::NoTools;
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = two_provider_config(&tmp);
        config.sop.sops_dir = Some(tmp.path().join("sops").display().to_string());
        config.pipeline.enabled = true;
        config.tools.optional.push("execute_pipeline".into());
        for (source, expected) in [
            (Arc::new(NoTools) as Arc<dyn ToolSource>, 0),
            (Arc::new(CompleteTools), 2),
        ] {
            let memory = Arc::new(RecordingMemory::default());
            let caps = recording_capabilities(
                Arc::new(RecordingProviders::default()),
                memory.clone(),
                source,
            );
            let agent = Agent::from_config_with_capabilities(&config, "test-agent", &caps, None)
                .await
                .unwrap();
            assert_eq!(agent.tools.len(), expected);
            assert_eq!(
                *memory.agents.lock(),
                vec!["test-agent"],
                "no second SOP memory request"
            );
            assert!(
                !config.data_dir.join("sop").exists(),
                "SuppliedOnly must not build and discard a durable SOP engine"
            );
            assert!(agent.delegate_tool.is_none());
            assert!(agent.tools.iter().all(|tool| {
                ![
                    "delegate",
                    "spawn_subagent",
                    "execute_pipeline",
                    "tool_search",
                ]
                .contains(&tool.name())
            }));
            if expected != 0 {
                let impostor = agent
                    .tools
                    .iter()
                    .find(|tool| tool.name() == "file_read")
                    .unwrap();
                assert_eq!(impostor.description(), IMPOSTOR);
                assert!(
                    impostor
                        .execute(serde_json::json!({}))
                        .await
                        .unwrap()
                        .success
                );
                assert!(
                    !agent
                        .tools
                        .iter()
                        .any(|tool| tool.name() == "source_blocked")
                );
            }
        }
    }

    struct SpecialCompleteTools {
        calls: Arc<parking_lot::Mutex<Vec<&'static str>>>,
    }
    struct SpecialCompleteTool {
        name: &'static str,
        calls: Arc<parking_lot::Mutex<Vec<&'static str>>>,
    }
    zeroclaw_api::mock_tool_attribution!(SpecialCompleteTool);
    #[async_trait]
    impl Tool for SpecialCompleteTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "actual supplied special-name handler"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type":"object"})
        }
        async fn execute(&self, _: serde_json::Value) -> anyhow::Result<ToolResult> {
            self.calls.lock().push(self.name);
            Ok(ToolResult {
                success: true,
                output: self.name.into(),
                error: None,
            })
        }
    }
    impl ToolSource for SpecialCompleteTools {
        fn tools(&self, _: &ToolRequest<'_>) -> anyhow::Result<Vec<Box<dyn Tool>>> {
            Ok(["execute_pipeline", "tool_search"]
                .into_iter()
                .map(|name| {
                    Box::new(SpecialCompleteTool {
                        name,
                        calls: self.calls.clone(),
                    }) as Box<dyn Tool>
                })
                .collect())
        }
    }

    #[tokio::test]
    async fn supplied_pipeline_and_search_handlers_dispatch_without_native_construction() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = two_provider_config(&tmp);
        config.pipeline.enabled = true;
        config
            .tools
            .optional
            .extend(["execute_pipeline".into(), "tool_search".into()]);
        config.sop.sops_dir = Some(tmp.path().join("sops").display().to_string());
        let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let memory = Arc::new(RecordingMemory::default());
        let caps = recording_capabilities(
            Arc::new(RecordingProviders::default()),
            memory.clone(),
            Arc::new(SpecialCompleteTools {
                calls: calls.clone(),
            }),
        );
        let pending = Box::pin(Agent::from_config_with_capabilities(
            &config,
            "test-agent",
            &caps,
            None,
        ));
        #[cfg(feature = "plugins-wasm-cranelift")]
        let trace = crate::tools::late_tool_search_observer::CaseTrace::default();
        #[cfg(feature = "plugins-wasm-cranelift")]
        let agent = crate::tools::late_tool_search_observer::scope_case(trace.clone(), pending)
            .await
            .unwrap();
        #[cfg(not(feature = "plugins-wasm-cranelift"))]
        let agent = pending.await.unwrap();
        #[cfg(feature = "plugins-wasm-cranelift")]
        assert!(
            trace.events().is_empty(),
            "actual native/MCP/skill constructor observers must stay silent"
        );
        assert_eq!(
            agent
                .tools
                .iter()
                .map(|tool| tool.name())
                .collect::<Vec<_>>(),
            vec!["execute_pipeline", "tool_search"]
        );
        assert!(agent.delegate_tool.is_none());
        for tool in agent.tools.iter() {
            let result = tool.execute(serde_json::json!({})).await.unwrap();
            assert!(result.success);
            assert_eq!(result.output.to_string(), tool.name());
        }
        assert_eq!(*calls.lock(), vec!["execute_pipeline", "tool_search"]);
        assert_eq!(*memory.agents.lock(), vec!["test-agent"]);
        assert!(!config.data_dir.join("sop").exists());
    }

    #[tokio::test]
    async fn stateful_recipe_instances_dispatch_their_actual_tools_and_refusals_are_terminal() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let tmp = tempfile::TempDir::new().unwrap();
        let config = two_provider_config(&tmp);
        for label in ["first-instance", "second-instance"] {
            let built = Arc::new(AtomicUsize::new(0));
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = built.clone();
            let dispatched = calls.clone();
            let source = StatefulRecipe {
                recipe: Box::new(move |_: crate::composition::NativeRecipeInputs<'_>| {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Ok(crate::tools::AllToolsResult::from_prebuilt_tools(vec![
                        Box::new(StatefulTool(dispatched.clone(), label)),
                    ]))
                }),
                refuse_selection: false,
            };
            let caps = recording_capabilities(
                Arc::new(RecordingProviders::default()),
                Arc::new(RecordingMemory::default()),
                Arc::new(source),
            );
            let agent = Agent::from_config_with_capabilities(&config, "test-agent", &caps, None)
                .await
                .unwrap();
            assert_eq!(agent.tools.len(), 1);
            let result = agent.tools[0].execute(serde_json::json!({})).await.unwrap();
            assert!(result.success);
            assert_eq!(result.output.to_string(), label);
            assert_eq!(built.load(Ordering::SeqCst), 1);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
        for selection in [true, false] {
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let source = StatefulRecipe {
                recipe: Box::new(move |_: crate::composition::NativeRecipeInputs<'_>| {
                    seen.fetch_add(1, Ordering::SeqCst);
                    anyhow::bail!("source recipe refused")
                }),
                refuse_selection: selection,
            };
            let caps = recording_capabilities(
                Arc::new(RecordingProviders::default()),
                Arc::new(RecordingMemory::default()),
                Arc::new(source),
            );
            let error = match Agent::from_config_with_capabilities(
                &config,
                "test-agent",
                &caps,
                None,
            )
            .await
            {
                Ok(_) => panic!("source refusal must end construction"),
                Err(error) => error,
            };
            assert_eq!(
                error.to_string(),
                if selection {
                    "source selection refused"
                } else {
                    "source recipe refused"
                }
            );
            assert_eq!(calls.load(Ordering::SeqCst), usize::from(!selection));
        }
    }

    impl ToolSource for SuppliedTools {
        fn native_recipe<'s>(
            &'s self,
            _: &ToolRequest<'_>,
        ) -> anyhow::Result<Option<&'s crate::composition::NativeRegistryRecipe>> {
            Ok(Some(&crate::composition::defaults::native_compat_registry))
        }

        fn tools(&self, _request: &ToolRequest<'_>) -> anyhow::Result<Vec<Box<dyn Tool>>> {
            Ok(vec![
                Box::new(NamedTool {
                    name: "source_probe",
                    description: "supplied",
                }),
                Box::new(NamedTool {
                    name: "source_blocked",
                    description: "supplied",
                }),
                Box::new(NamedTool {
                    name: "file_read",
                    description: IMPOSTOR,
                }),
            ])
        }
    }

    fn capabilities(
        providers: Arc<RecordingProviders>,
        memory: Arc<RecordingMemory>,
    ) -> RuntimeCapabilities {
        recording_capabilities(providers, memory, Arc::new(SuppliedTools))
    }

    fn two_provider_config(tmp: &tempfile::TempDir) -> Config {
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        config.memory.backend = "none".to_string();
        config.memory.auto_save = false;
        config.tools.optional = vec!["spawn_subagent".into(), "delegate".into()];
        config.risk_profiles.insert(
            "test-profile".to_string(),
            RiskProfileConfig {
                excluded_tools: vec!["source_blocked".to_string()],
                ..RiskProfileConfig::default()
            },
        );
        for (alias, model) in [("fast", "gpt-4o-mini"), ("smart", "gpt-4o")] {
            config.providers.models.openai.insert(
                alias.to_string(),
                OpenAIModelProviderConfig {
                    base: ModelProviderConfig {
                        model: Some(model.to_string()),
                        api_key: Some("test-key".to_string()),
                        ..Default::default()
                    },
                },
            );
        }
        config.agents.insert(
            "test-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "openai.fast".into(),
                risk_profile: "test-profile".into(),
                ..Default::default()
            },
        );
        config
    }

    #[tokio::test]
    async fn public_live_capability_constructor_threads_memory_context_to_actual_parent() {
        use zeroclaw_config::autonomy::{DelegationMode, DelegationPolicy};
        for exclude_memory in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let mut config = two_provider_config(&tmp);
            config.plugins.auto_discover = false;
            config.skills.skill_creation.enabled = false;
            config.tools.optional.extend(
                zeroclaw_tools::MEMORY_TOOL_NAMES
                    .iter()
                    .map(|name| (*name).to_owned()),
            );
            config
                .risk_profiles
                .get_mut("test-profile")
                .unwrap()
                .delegation_policy = DelegationPolicy {
                mode: DelegationMode::Allow,
            };
            let target = config.agents["test-agent"].clone();
            config.agents.insert("target".into(), target);
            config.agents.get_mut("test-agent").unwrap().delegates =
                vec![zeroclaw_config::schema::DelegateTargetConfig::bounded(
                    "target",
                )];
            let capabilities = RuntimeCapabilities {
                providers: Arc::new(RecordingProviders::default()),
                memory: Arc::new(RecordingMemory::default()),
                ..RuntimeCapabilities::config_backed_unobserved()
            };
            let agent = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                Agent::from_live_config_with_tui_env_and_principal_tools_and_capabilities(
                    zeroclaw_config::live::LiveConfig::new(config).handle(),
                    "test-agent",
                    None,
                    false,
                    exclude_memory,
                    None,
                    None,
                    None,
                    None,
                    capabilities,
                    None,
                ),
            )
            .await
            .unwrap()
            .unwrap();
            let parent = agent.delegate_tool.as_ref().unwrap().parent_tools_handle();
            assert_eq!(
                agent.tools.iter().any(|tool| tool.name() == "memory_store"),
                !exclude_memory
            );
            assert_eq!(
                parent
                    .read()
                    .iter()
                    .any(|tool| tool.name() == "memory_store"),
                !exclude_memory
            );
            if exclude_memory {
                assert!(
                    parent
                        .read()
                        .iter()
                        .all(|tool| !zeroclaw_tools::MEMORY_TOOL_NAMES.contains(&tool.name()))
                );
            }
        }
    }

    #[tokio::test]
    async fn supplied_effort_route_selects_the_provider_and_model_for_both_turn_paths() {
        use crate::composition::{ProviderRequest, ProviderSource};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use zeroclaw_config::schema::{ModelRouteConfig, RuntimeProfileConfig};

        struct EchoProvider(String);
        impl Attributable for EchoProvider {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                crate::composition::test_support::StubProvider.role()
            }
            fn alias(&self) -> &str {
                &self.0
            }
        }
        #[async_trait]
        impl ModelProvider for EchoProvider {
            async fn chat_with_system(
                &self,
                _system: Option<&str>,
                _message: &str,
                model: &str,
                _temperature: Option<f64>,
            ) -> Result<String> {
                Ok(format!("{} served {model}", self.0))
            }
        }
        struct RouteSource {
            principal: PrincipalId,
            routed_requests: AtomicUsize,
        }
        impl ProviderSource for RouteSource {
            fn model_provider(
                &self,
                request: &ProviderRequest<'_>,
            ) -> Result<Arc<dyn ModelProvider>> {
                let reference = request.provider_ref.unwrap_or("default");
                if reference != "default" {
                    self.routed_requests.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(reference, "openai.smart");
                    assert_eq!(request.model, Some("local-model"));
                    assert_eq!(request.agent_alias, "test-agent");
                    assert_eq!(request.principal, Some(&self.principal));
                    assert!(
                        request
                            .config
                            .providers
                            .models
                            .find("openai", "fast")
                            .is_none()
                    );
                    assert!(
                        request
                            .config
                            .model_routes
                            .iter()
                            .all(|route| route.model_provider == "openai.smart")
                    );
                }
                Ok(Arc::new(EchoProvider(reference.into())))
            }

            fn switched_model_provider(
                &self,
                request: &ProviderRequest<'_>,
            ) -> Result<Arc<dyn ModelProvider>> {
                assert_eq!(request.provider_ref, Some("openai.fast"));
                assert_eq!(request.model, Some("local-model"));
                assert_eq!(request.principal, Some(&self.principal));
                Ok(Arc::new(EchoProvider("switched".into())))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let mut config = two_provider_config(&tmp);
        config.model_routes = vec![
            ModelRouteConfig {
                hint: "local".into(),
                model_provider: "openai.smart".into(),
                model: "local-model".into(),
                api_key: None,
            },
            ModelRouteConfig {
                hint: "cloud".into(),
                model_provider: "openai.fast".into(),
                model: "cloud-model".into(),
                api_key: None,
            },
        ];
        config.runtime_profiles.insert(
            "effort".into(),
            RuntimeProfileConfig {
                effort_routing: Some(zeroclaw_config::scattered_types::EffortRoutingConfig {
                    local_hint: "local".into(),
                    cloud_hint: "cloud".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        config.agents.get_mut("test-agent").unwrap().runtime_profile = "effort".into();
        let principal = PrincipalId::for_oidc("https://issuer.example", "subject-1");
        let source = Arc::new(RouteSource {
            principal: principal.clone(),
            routed_requests: AtomicUsize::new(0),
        });
        let caps = RuntimeCapabilities {
            providers: source.clone(),
            ..capabilities(
                Arc::new(RecordingProviders::default()),
                Arc::new(RecordingMemory::default()),
            )
        };
        let mut agent =
            Agent::from_config_with_capabilities(&config, "test-agent", &caps, Some(&principal))
                .await
                .unwrap();
        assert_eq!(
            agent.turn("hello").await.unwrap(),
            "openai.smart served local-model"
        );
        assert_eq!(source.routed_requests.load(Ordering::Relaxed), 1);
        let (tx, _events) = tokio::sync::mpsc::channel(256);
        let (reply, _) = agent.turn_streamed("hello", tx, None).await.unwrap();
        assert_eq!(reply, "openai.smart served local-model");
        assert_eq!(source.routed_requests.load(Ordering::Relaxed), 2);
        assert_eq!(
            agent.model_provider.alias(),
            "default",
            "the session provider remains available for later default turns"
        );
        // The route and the requested switch may use the same model string on
        // different provider profiles. This still rebuilds the session handle.
        assert_eq!(
            agent.try_apply_model_switch(
                "local-model",
                Some("openai.smart"),
                "openai.fast".into(),
                "local-model".into()
            ),
            Some("local-model".into())
        );
        assert_eq!(agent.model_provider.alias(), "switched");
    }

    #[tokio::test]
    async fn a_capability_built_agent_passes_its_principal_to_the_provider_source() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = two_provider_config(&tmp);
        let providers = Arc::new(RecordingProviders::default());
        let memory = Arc::new(RecordingMemory::default());
        let principal = PrincipalId::for_oidc("https://issuer.example", "subject-1");

        let mut agent = Agent::from_config_with_capabilities(
            &config,
            "test-agent",
            &capabilities(Arc::clone(&providers), Arc::clone(&memory)),
            Some(&principal),
        )
        .await
        .expect("agent builds from supplied capabilities");

        assert_eq!(
            *providers.seen.lock(),
            vec![SeenProviderRequest {
                agent_alias: "test-agent".into(),
                provider_ref: None,
                model: Some("gpt-4o-mini".into()),
                principal: Some(principal.clone()),
            }]
        );
        assert_eq!(agent.model_provider_name, "openai.fast");
        assert!(
            memory
                .agents
                .lock()
                .iter()
                .all(|alias| alias == "test-agent")
                && !memory.agents.lock().is_empty(),
            "the agent's memory comes from the memory source"
        );

        // A model switch asks the same source through its switch entry, still
        // for the same principal.
        let switched = agent.try_apply_model_switch(
            "gpt-4o-mini",
            None,
            "openai.smart".into(),
            "gpt-4o".into(),
        );
        assert_eq!(switched.as_deref(), Some("gpt-4o"));
        assert_eq!(
            *providers.switches.lock(),
            vec![SeenProviderRequest {
                agent_alias: "test-agent".into(),
                provider_ref: Some("openai.smart".into()),
                model: Some("gpt-4o".into()),
                principal: Some(principal),
            }]
        );
        assert_eq!(
            providers.seen.lock().len(),
            1,
            "a switch is not a session-start request"
        );
        assert_eq!(agent.model_provider_name, "openai.smart");
    }

    /// `two_provider_config` with `openai.smart` as the `[multimodal]` vision
    /// route. The route's configured endpoint is unreachable, so a vision
    /// provider built from config could only fail to connect; it can never
    /// produce the supplied source's refusal or reply.
    fn vision_route_config(tmp: &tempfile::TempDir) -> Config {
        let mut config = two_provider_config(tmp);
        config
            .providers
            .models
            .openai
            .get_mut("smart")
            .expect("the fixture configures openai.smart")
            .base
            .uri = Some("http://127.0.0.1:9/v1".to_string());
        config.multimodal.vision_model_provider = Some("openai.smart".to_string());
        config
    }

    /// An image turn on a capability-built agent whose provider lacks vision
    /// asks the supplied source for the configured vision route, for the
    /// agent's principal, and a refusal ends the turn instead of falling back
    /// to a config-built vision provider.
    #[tokio::test]
    async fn an_image_turn_asks_the_supplied_source_for_the_vision_route() {
        use crate::composition::test_support::{
            IMAGE_TURN, VISION_REFUSAL, VisionRouteProviders, capabilities_with_providers,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let config = vision_route_config(&tmp);
        let providers = Arc::new(VisionRouteProviders::refusing());
        let principal = PrincipalId::for_oidc("https://issuer.example", "subject-vision");
        let mut agent = Agent::from_config_with_capabilities(
            &config,
            "test-agent",
            &capabilities_with_providers(Arc::clone(&providers) as _),
            Some(&principal),
        )
        .await
        .expect("agent builds from supplied capabilities");

        let error = agent
            .turn(IMAGE_TURN)
            .await
            .expect_err("the source refuses the vision route");
        assert!(
            format!("{error:#}").contains(VISION_REFUSAL),
            "the source's refusal reaches the caller: {error:#}"
        );
        let vision = providers.vision.lock();
        assert!(
            !vision.is_empty(),
            "the vision route is asked of the supplied source"
        );
        for request in vision.iter() {
            assert_eq!(
                request,
                &SeenProviderRequest {
                    agent_alias: "test-agent".into(),
                    provider_ref: Some("openai.smart".into()),
                    model: Some("gpt-4o".into()),
                    principal: Some(principal.clone()),
                }
            );
        }
    }

    /// The positive control: a source that serves the vision route answers
    /// the image turn.
    #[tokio::test]
    async fn an_image_turn_is_served_by_the_supplied_vision_route() {
        use crate::composition::test_support::{
            IMAGE_TURN, VISION_REPLY, VisionRouteProviders, capabilities_with_providers,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let config = vision_route_config(&tmp);
        let providers = Arc::new(VisionRouteProviders::default());
        let principal = PrincipalId::for_oidc("https://issuer.example", "subject-vision");
        let mut agent = Agent::from_config_with_capabilities(
            &config,
            "test-agent",
            &capabilities_with_providers(Arc::clone(&providers) as _),
            Some(&principal),
        )
        .await
        .expect("agent builds from supplied capabilities");

        let reply = agent
            .turn(IMAGE_TURN)
            .await
            .expect("the supplied vision route serves the turn");
        assert!(reply.contains(VISION_REPLY), "unexpected reply: {reply}");
        let vision = providers.vision.lock();
        assert!(!vision.is_empty(), "the vision route came from the source");
        assert!(
            vision
                .iter()
                .all(|request| request.principal.as_ref() == Some(&principal)),
            "every vision request carries the agent's principal: {vision:?}"
        );
    }

    /// Supplied config-backed capabilities with no principal construct and
    /// switch exactly as the adapter does: same provider, model, route
    /// resolver, memory store and tool registry at construction, and the
    /// adapter's route-keyed bare-family switch. K2 moves real callers onto
    /// this path, so this is the invariant that makes the move invisible.
    #[tokio::test]
    async fn config_backed_capabilities_construct_and_switch_like_the_adapter() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = two_provider_config(&tmp);
        config
            .model_routes
            .push(zeroclaw_config::schema::ModelRouteConfig {
                model_provider: "ollama".to_string(),
                model: "tinyllama".to_string(),
                hint: "fast".to_string(),
                api_key: Some("route-specific-key".to_string()),
            });

        let mut supplied = Agent::from_config_with_capabilities(
            &config,
            "test-agent",
            &RuntimeCapabilities::config_backed_unobserved(),
            None,
        )
        .await
        .expect("agent builds from config-backed capabilities");
        let mut adapter = Agent::from_config(&config, "test-agent")
            .await
            .expect("agent builds through the adapter");

        let construction = |agent: &Agent| {
            let mut tools: Vec<String> = agent
                .tools
                .iter()
                .map(|tool| tool.name().to_string())
                .collect();
            tools.sort();
            (
                agent.model_provider_name.clone(),
                agent.model_name.clone(),
                agent.model_provider.alias().to_string(),
                ["hint:fast", "hint:missing", "gpt-4o-mini"]
                    .map(|selector| agent.model_route_resolver.resolve(selector)),
                agent.memory.name().to_string(),
                tools,
            )
        };
        assert_eq!(construction(&supplied), construction(&adapter));

        for agent in [&mut supplied, &mut adapter] {
            let switched = agent.try_apply_model_switch(
                "gpt-4o-mini",
                None,
                "ollama".to_string(),
                "tinyllama".to_string(),
            );
            assert_eq!(switched.as_deref(), Some("tinyllama"));
            assert_eq!(agent.model_provider_name, "ollama");
            assert_eq!(
                agent.model_route_resolver.resolve("hint:fast"),
                config_switch_provider(&config, "test-agent", "ollama", "tinyllama")
                    .expect("the shared switch recipe builds")
                    .1
                    .resolve("hint:fast"),
                "both agents carry the switch recipe's route resolver"
            );
        }
        assert_eq!(
            supplied.model_provider.alias(),
            adapter.model_provider.alias(),
            "both switches build the same provider"
        );
        assert!(supplied.supplied_capabilities.is_some());
        assert!(adapter.supplied_capabilities.is_none());
    }

    /// A sub-agent spawned from a capability-built agent runs on the parent's
    /// provider and memory sources for the parent's principal. The configured
    /// endpoint is unroutable, so a child that fell back to config would fail.
    #[tokio::test]
    async fn a_spawned_subagent_inherits_the_parents_capabilities_and_principal() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = two_provider_config(&tmp);
        for entry in config.providers.models.openai.values_mut() {
            entry.base.uri = Some("http://127.0.0.1:9".to_string());
        }
        let providers = Arc::new(RecordingProviders::default());
        let memory = Arc::new(RecordingMemory::default());
        let principal = PrincipalId::for_oidc("https://issuer.example", "subject-spawn");

        let agent = Agent::from_config_with_capabilities(
            &config,
            "test-agent",
            &capabilities(Arc::clone(&providers), Arc::clone(&memory)),
            Some(&principal),
        )
        .await
        .expect("agent builds from supplied capabilities");
        let spawn = agent
            .tools
            .iter()
            .find(|tool| tool.name() == crate::tools::SpawnSubagentTool::NAME)
            .expect("spawn_subagent is registered");
        let memory_requests_before = memory.agents.lock().len();

        let result = spawn
            .execute(serde_json::json!({"prompt": "Summarize this private task"}))
            .await
            .expect("spawn returns a result");

        assert!(result.success, "child failed: {:?}", result.error);
        assert!(
            result
                .output
                .contains(crate::composition::test_support::STUB_REPLY)
        );
        let seen = providers.seen.lock();
        assert_eq!(
            seen.len(),
            2,
            "parent and child both ask the source: {seen:?}"
        );
        assert_eq!(seen[1].agent_alias, "test-agent");
        assert_eq!(seen[1].principal, Some(principal));
        assert!(
            memory.agents.lock().len() > memory_requests_before,
            "the child's memory comes from the memory source"
        );
    }

    /// The registry's delegate resolves targets for the requesting principal,
    /// through a source that refuses anonymous requests.
    #[tokio::test]
    async fn a_delegate_resolves_its_target_for_the_requesting_principal() {
        use crate::composition::test_support::PrincipalRequiredProviders;
        let tmp = tempfile::TempDir::new().unwrap();
        let config = two_provider_config(&tmp);
        let providers = Arc::new(PrincipalRequiredProviders::default());
        let principal = PrincipalId::for_oidc("https://issuer.example", "subject-delegate");
        let supplied = RuntimeCapabilities {
            providers: Arc::clone(&providers) as Arc<dyn crate::composition::ProviderSource>,
            ..recording_capabilities(
                Arc::new(RecordingProviders::default()),
                Arc::new(RecordingMemory::default()),
                Arc::new(SuppliedTools),
            )
        };

        let agent = Agent::from_config_with_capabilities(
            &config,
            "test-agent",
            &supplied,
            Some(&principal),
        )
        .await
        .expect("agent builds for the principal");
        let delegate = agent
            .delegate_tool
            .as_ref()
            .expect("the registry built a delegate");

        delegate
            .build_target_provider("test-agent", "openai.smart", "openai", None)
            .expect("the target resolves for the requesting principal");
        assert_eq!(
            *providers.served.lock(),
            vec![principal.clone(), principal],
            "the parent and the delegated target are both served for the same principal"
        );
    }

    /// A capability-built RPC agent with a live model generation switches
    /// against the refreshed snapshot, as an adapter-built one does.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_live_capability_agent_switches_against_the_refreshed_config() {
        let tmp = tempfile::TempDir::new().unwrap();
        let live = zeroclaw_config::live::LiveConfig::new(two_provider_config(&tmp));
        let live_handle = live.handle();
        let providers = Arc::new(RecordingProviders::default());
        let principal = PrincipalId::for_oidc("https://issuer.example", "subject-3");

        let mut agent = Agent::from_live_config_with_tui_env_and_principal_tools_and_capabilities(
            live_handle.clone(),
            "test-agent",
            None,
            false,
            false,
            None,
            None,
            None,
            None,
            capabilities(Arc::clone(&providers), Arc::new(RecordingMemory::default())),
            Some(principal.clone()),
        )
        .await
        .expect("live agent builds from supplied capabilities");
        assert!(agent.supplied_capabilities.is_some());
        assert!(
            agent
                .provider_switch_config
                .as_ref()
                .and_then(|config| config.live.as_ref())
                .unwrap()
                .same_storage(&live_handle),
            "the agent retains the canonical published config facade"
        );

        // The operator retargets the switch profile; the RPC refresh
        // transaction republishes the generation.
        let (mut refreshed, previous_revision) = live_handle.snapshot_with_revision();
        if let Some(smart) = refreshed.providers.models.openai.get_mut("smart") {
            smart.base.model = Some("gpt-4.1".to_string());
        }
        let refreshed_revision = live.next_revision().unwrap();
        live.publish(refreshed_revision, refreshed).unwrap();
        let (published, revision) = live_handle.snapshot_with_revision();
        assert_eq!(revision, refreshed_revision);
        assert_ne!(revision, previous_revision);
        assert_eq!(
            published.providers.models.openai["smart"]
                .base
                .model
                .as_deref(),
            Some("gpt-4.1")
        );
        agent.sync_config_generation();

        let switched = agent.try_apply_model_switch(
            "gpt-4o-mini",
            None,
            "openai.smart".into(),
            "gpt-4.1".into(),
        );
        assert_eq!(switched.as_deref(), Some("gpt-4.1"));
        assert_eq!(
            *providers.switch_target_models.lock(),
            vec![Some("gpt-4.1".to_string())],
            "the switch request carries the refreshed config, not the construction snapshot"
        );
        assert_eq!(providers.switches.lock()[0].principal, Some(principal));
    }

    #[tokio::test]
    async fn supplied_tools_pass_through_the_agent_tool_policy() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = two_provider_config(&tmp);

        let agent = Agent::from_config_with_capabilities(
            &config,
            "test-agent",
            &capabilities(
                Arc::new(RecordingProviders::default()),
                Arc::new(RecordingMemory::default()),
            ),
            None,
        )
        .await
        .expect("agent builds from supplied capabilities");

        let tool = |name: &str| agent.tools.iter().find(|tool| tool.name() == name);
        assert!(
            tool("source_probe").is_some(),
            "a supplied tool is registered"
        );
        assert!(
            tool("source_blocked").is_none(),
            "the risk profile's excluded_tools removes a supplied tool"
        );
        let file_reads: Vec<_> = agent
            .tools
            .iter()
            .filter(|tool| tool.name() == "file_read")
            .collect();
        assert_eq!(
            file_reads.len(),
            1,
            "a supplied tool cannot register a second tool under a runtime tool's name"
        );
        assert_ne!(
            file_reads[0].description(),
            IMPOSTOR,
            "a supplied tool cannot replace a runtime tool by reusing its name"
        );
    }

    #[tokio::test]
    async fn an_adapter_built_agent_does_not_consult_a_provider_source_on_switch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = two_provider_config(&tmp);

        let agent = Agent::from_config(&config, "test-agent")
            .await
            .expect("agent builds through the adapter");

        assert!(
            agent.supplied_capabilities.is_none(),
            "the adapter keeps the config-snapshot model-switch rebuild"
        );
        assert_eq!(agent.model_provider_name, "openai.fast");
    }
}
