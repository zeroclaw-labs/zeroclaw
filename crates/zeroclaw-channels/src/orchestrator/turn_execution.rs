//! Primary channel turn context shared by ordinary and Goal workers.
//!
//! Scheduling, history persistence, delivery and verifier work stay with
//! their existing owners. Only foreground parent calls enter this context.

use std::{collections::HashSet, fmt::Write as _, sync::Arc};
use zeroclaw_api::{
    channel::ChannelMessage,
    conversation_binding::{ActiveConversation, ConversationSurface},
};
use zeroclaw_providers::ModelProvider;
use zeroclaw_runtime::{
    agent::{
        loop_::{
            LoopKnobs, ResolvedAgentExecution, ResolvedIo, ResolvedModelAccess,
            ResolvedRuntimeKnobs, scope_session_key, scope_thread_id,
        },
        memory_inject::TurnMemory,
    },
    approval::ApprovalManager,
    observability::Observer,
    security::channel_restriction::with_inherited_channel_tool_restriction,
};

use super::{
    ChannelRouteSelection, ChannelRuntimeContext, ChannelRuntimeDefaultsSnapshot,
    ChannelThinkingResolution, resolve_channel_context_limits,
};

/// Borrow the authenticated host inputs for just one primary turn. This
/// context does not outlive admission or grant access to independent children.
pub(super) struct PrimaryChannelTurn<'a> {
    /// Existing channel owner, including the sealed registry and policy.
    context: &'a ChannelRuntimeContext,
    /// Admitting message, not verifier feedback or the projected transcript.
    message: &'a ChannelMessage,
    /// Canonical session key selected by ingress, including its thread scope.
    history_key: &'a str,
    /// Originating restriction for child work that assembles its own tool set.
    restriction: Option<Arc<[String]>>,
    /// Admission-derived exclusions for primary prompt and dispatch.
    excluded_tools: Vec<String>,
}

/// Route choice and access constraints that must survive in-turn switches.
pub(super) struct PrimaryRoute {
    /// Effective initial provider/model, not necessarily the stored selection.
    pub(super) route: ChannelRouteSelection,
    /// A scoped choice shadows but cannot replace the underlying sender route.
    pub(super) route_is_scoped: bool,
    /// Physical attempt ceiling, also enforced on tools and vision requests.
    pub(super) attempt_allowlist: Option<Arc<HashSet<String>>>,
}

impl<'a> PrimaryChannelTurn<'a> {
    pub(super) fn new(
        context: &'a ChannelRuntimeContext,
        message: &'a ChannelMessage,
        history_key: &'a str,
    ) -> Self {
        let restriction = super::channel_tool_restriction(context, message);
        let excluded_tools = super::channel_turn_excluded_tools(context, message, &restriction);
        Self {
            context,
            message,
            history_key,
            restriction: (!restriction.is_empty()).then(|| restriction.into()),
            excluded_tools,
        }
    }

    pub(super) fn for_goal(
        context: &'a ChannelRuntimeContext,
        message: &'a ChannelMessage,
        history_key: &'a str,
    ) -> Self {
        let mut primary = Self::new(context, message, history_key);
        if primary.restriction.is_some() {
            zeroclaw_runtime::security::channel_restriction::exclude_registered_matches(
                context.tools_registry.as_ref(),
                &mut primary.excluded_tools,
            );
        }
        primary
    }

    pub(super) fn restriction(&self) -> &[String] {
        self.restriction.as_deref().unwrap_or_default()
    }

    /// Effort classification excludes media markers and enrichment. Legacy
    /// query classification instead receives the ordinary full query.
    pub(super) fn select_route(
        &self,
        defaults: &ChannelRuntimeDefaultsSnapshot,
        effort_text: &str,
        query: &str,
    ) -> Option<PrimaryRoute> {
        let ctx = self.context;
        let (mut route, route_is_scoped) =
            super::get_route_selection_with_scope(ctx, self.message, self.history_key, defaults);
        let mut attempt_allowlist = None;
        let agent = defaults
            .config
            .resolved_agent_config(ctx.agent_alias.as_str());
        if let Some(policy) = agent
            .as_ref()
            .and_then(|agent| agent.resolved.effort_routing.as_ref())
        {
            if route.automatic {
                let Some(selection) = zeroclaw_runtime::agent::eval::resolve_effort_route(
                    policy,
                    &defaults.config.model_routes,
                    effort_text,
                ) else {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_category(::zeroclaw_log::EventCategory::Provider)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                        "effort routing is enabled but its local/cloud hints are missing or ambiguous"
                    );
                    return None;
                };
                zeroclaw_runtime::agent::eval::log_effort_route_selection(
                    &selection,
                    effort_text.len(),
                    "channel",
                );
                attempt_allowlist = Some(Arc::new(selection.allowed_provider_refs));
                route = ChannelRouteSelection {
                    model_provider: selection.route.model_provider.clone(),
                    model: selection.route.model.clone(),
                    automatic: true,
                    api_key: selection.route.api_key.clone(),
                };
            }
        } else if let Some(hint) =
            zeroclaw_runtime::agent::classifier::classify(&ctx.query_classification, query)
            && let Some(matched) = ctx
                .model_routes
                .iter()
                .find(|r| r.hint.eq_ignore_ascii_case(&hint))
        {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"hint": hint.as_str(), "model_provider": matched.model_provider.as_str(), "model": matched.model.as_str()})),
                "Channel message classified — overriding route"
            );
            route = ChannelRouteSelection {
                model_provider: matched.model_provider.clone(),
                model: matched.model.clone(),
                automatic: true,
                api_key: matched.api_key.clone(),
            };
        }
        Some(PrimaryRoute {
            route,
            route_is_scoped,
            attempt_allowlist,
        })
    }

    pub(super) fn excluded_tools(&self) -> &[String] {
        &self.excluded_tools
    }

    /// Build the host-owned prompt before any Goal-specific framing.
    pub(super) fn system_prompt(
        &self,
        provider: &dyn ModelProvider,
        route: &ChannelRouteSelection,
        thinking: &ChannelThinkingResolution,
        host_prompt: &str,
        refresh: bool,
    ) -> String {
        let ctx = self.context;
        let msg = self.message;
        let excluded = self.excluded_tools();
        let native = zeroclaw_runtime::agent::loop_::native_tool_specs_present_for_turn(
            provider,
            &route.model,
            ctx.tools_registry.as_ref(),
            excluded,
            ctx.activated_tools.as_ref(),
        )
        .unwrap_or(false);
        let protocol = super::callable_protocol_exposed_for_channel_turn(
            native,
            ctx.agent_cfg.resolved.strict_tool_parsing,
            host_prompt,
        );
        // Room purpose belongs to the exact alias and reply target. A
        // fallback channel handle must not contribute another room's purpose.
        let room_purpose = ctx
            .channels_by_name
            .get(&super::channel_key_for_message(msg))
            .and_then(|channel| channel.room_context(&msg.reply_target))
            .and_then(|room| room.purpose);
        let base = super::system_prompt_for_channel_turn(
            ctx,
            host_prompt,
            refresh,
            protocol,
            excluded,
            room_purpose.as_deref(),
        );
        let mut prompt = super::build_channel_system_prompt_for_message_with_signal(
            &base,
            msg,
            super::find_channel_for_message(&ctx.channels_by_name, msg),
            native,
        );
        if !excluded.iter().any(|name| name == "send_message_to_peer")
            && super::send_message_to_peer_tool_available(ctx, msg)
            && let Some(channel_ref) = super::peer_prompt_channel_ref(ctx, msg)
        {
            let peer_map =
                zeroclaw_runtime::tools::send_message_to_peer::render_sender_peer_map_for_channel(
                    ctx.prompt_config.as_ref(),
                    ctx.agent_alias.as_str(),
                    &channel_ref,
                );
            if !peer_map.is_empty() {
                let _ = write!(prompt, "\n\n{peer_map}");
            }
        }
        if let Some(prefix) = &thinking.params.system_prompt_prefix {
            prompt = format!("{prefix}\n\n{prompt}");
        }
        prompt
    }

    /// Memory belongs to the admitting message, not the selection query.
    pub(super) fn memory(
        &self,
        defaults: &ChannelRuntimeDefaultsSnapshot,
        goal: bool,
    ) -> TurnMemory<'a> {
        let ctx = self.context;
        let mut sessions: Vec<_> = super::sender_memory_session_ids(self.message, self.history_key)
            .into_iter()
            .map(Some)
            .collect();
        if super::is_group_reply_target(&self.message.reply_target) {
            sessions.push(Some(self.history_key.to_owned()));
        }
        let mut cfg = super::turn_memory_inject_config(defaults, &ctx.agent_alias);
        if goal {
            cfg.external_rerank = None;
        }
        TurnMemory {
            handle: ctx.memory.as_ref(),
            query: self.message.content.clone(),
            sessions,
            suppress: !defaults
                .config
                .effective_memory_auto_recall(&ctx.agent_alias),
            cfg,
        }
    }

    /// Install scopes where the loop is actually polled, not on its caller's
    /// task or for an entire Goal lifetime.
    pub(super) fn scope<'f, F: Future + Send + 'f>(
        &self,
        allowlist: Option<Arc<HashSet<String>>>,
        future: F,
    ) -> impl Future<Output = F::Output> + use<'f, F>
    where
        F::Output: 'f,
    {
        let msg = self.message;
        let thread = msg
            .interruption_scope_id
            .clone()
            .or_else(|| msg.thread_ts.clone())
            .or_else(|| Some(msg.id.clone()));
        let session = scope_session_key(Some(self.history_key.to_owned()), future);
        let active = zeroclaw_api::TOOL_LOOP_ACTIVE_CONVERSATION.scope(
            Some(ActiveConversation {
                surface: ConversationSurface::Channel,
                route: super::composite_channel_key(&msg.channel, msg.channel_alias.as_deref()),
                key: self.history_key.to_owned(),
                agent_alias: self.context.agent_alias.to_string(),
            }),
            session,
        );
        let scoped = zeroclaw_providers::reliable::scope_provider_attempt_allowlist(
            allowlist,
            scope_thread_id(thread, active),
        );
        with_inherited_channel_tool_restriction(self.restriction.clone(), scoped)
    }
}
pub(super) fn resolved_channel_execution<'a>(
    context: &'a ChannelRuntimeContext,
    model_provider: &'a dyn ModelProvider,
    route: &'a ChannelRouteSelection,
    observer: &'a dyn Observer,
    approval_manager: &'a ApprovalManager,
    loop_knobs: &'a LoopKnobs,
    excluded_tools: &'a [String],
    temperature: Option<f64>,
) -> ResolvedAgentExecution<'a> {
    ResolvedAgentExecution::resolve(
        ResolvedModelAccess {
            model_provider,
            provider_name: route.model_provider.as_str(),
            model: route.model.as_str(),
            dispatch_model: route.model.as_str(),
            temperature,
        },
        ResolvedIo {
            tools_registry: context.tools_registry.as_ref(),
            observer,
            silent: true,
            live_sop_interactive: false,
            approval: Some(approval_manager),
            // Preserve the same agent policy used by ordinary channel turns;
            // it governs whether image markers resolve before the no-vision
            // capability check is raised.
            security: Some(context.security.as_ref()),
            multimodal_config: &context.multimodal,
            config: Some(context.prompt_config.as_ref()),
            hooks: context.hooks.as_deref(),
            activated_tools: context.activated_tools.as_ref(),
            model_switch_callback: None,
            receipt_generator: context.receipt_generator.as_ref(),
        },
        ResolvedRuntimeKnobs {
            max_tool_iterations: context.max_tool_iterations,
            excluded_tools,
            dedup_exempt_tools: context.tool_call_dedup_exempt.as_ref(),
            pacing: &context.pacing,
            strict_tool_parsing: context.agent_cfg.resolved.strict_tool_parsing,
            parallel_tools: context.agent_cfg.resolved.parallel_tools,
            max_tool_result_chars: context.max_tool_result_chars,
            keep_tool_context_turns: context.agent_cfg.resolved.keep_tool_context_turns,
            context_limits: resolve_channel_context_limits(
                context.prompt_config.as_ref(),
                context.agent_alias.as_str(),
                route,
                context.context_token_budget,
            ),
            context_limits_resolver: None,
            knobs: loop_knobs,
        },
    )
}
