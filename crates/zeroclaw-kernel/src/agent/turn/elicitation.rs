//! Pre-turn tool-elicitation: a deterministic prescan of the IMMUTABLE
//! inbound message against callable tools' `invocation_triggers()`, decided
//! once per logical turn at the dispatch edge — before channel or memory
//! enrichment becomes provider-visible — and the one-line ephemeral hint the
//! engine injects on a recorded hit. Gated on the per-agent
//! `tool_elicitation` runtime-profile flag (default off) and on
//! `TurnOrigin::Channel` in v1. The model stays the decision-maker: the hint
//! nudges, it never forces a call, and the prescan never executes a tool.

use crate::tools::Tool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// Marker prefix identifying an injected elicitation hint to the model.
/// Informational only — idempotence is tracked in runtime-owned state (see
/// [`TurnElicitation`]), never by scanning content: user text can contain
/// this literal, and a content guard would let it suppress a real hint and
/// contaminate the hit-rate telemetry.
pub(crate) const HINT_PREFIX: &str = "[tool-hint]";

/// Runtime-owned per-turn elicitation state, keyed by turn id. The
/// decision is made ONCE per logical turn by [`prescan_inbound_for_elicitation`]
/// against the immutable inbound text — before any channel or memory
/// enrichment becomes provider-visible — and preserved for the whole turn,
/// no-match included, so a model-switch retry can never rescan enriched
/// history into a new hit. The engine only consumes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnElicitation {
    /// The prescan decision: the hinted tool, or `None` for a recorded
    /// no-match. Immutable once recorded.
    pub decision: Option<String>,
    /// Whether a provider request has carried the hint, for once-per-turn
    /// injection telemetry across iterations and model-switch re-entries.
    pub injected: bool,
    /// Whether the invocation-correlation event already fired.
    pub call_recorded: bool,
}

type HintedTurns = Mutex<HashMap<String, TurnElicitation>>;

/// Entries live exactly as long as their turn: the frame that owns the turn
/// id (and any model-switch retries) holds a [`TurnHintScope`] whose drop
/// removes them on every exit.
///
/// Only a recorded prescan decision creates the map. With the flag off for
/// every agent nothing is ever recorded, so every other access finds no map
/// and takes no lock.
static HINTED_TURNS: OnceLock<HintedTurns> = OnceLock::new();

fn lock_turns(
    turns: &'static HintedTurns,
) -> std::sync::MutexGuard<'static, HashMap<String, TurnElicitation>> {
    match turns.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// The map, if any turn in this process has recorded a decision.
fn recorded_turns() -> Option<std::sync::MutexGuard<'static, HashMap<String, TurnElicitation>>> {
    HINTED_TURNS.get().map(lock_turns)
}

/// This turn's elicitation state, if an inbound prescan recorded one.
pub(crate) fn state_for(turn_id: &str) -> Option<TurnElicitation> {
    recorded_turns()?.get(turn_id).cloned()
}

/// Record the prescan decision for this turn — hit or no-match — exactly
/// once; a later call for the same turn is ignored (first decision wins).
pub(crate) fn record_scan_decision(turn_id: &str, decision: Option<String>) {
    lock_turns(HINTED_TURNS.get_or_init(|| Mutex::new(HashMap::new())))
        .entry(turn_id.to_string())
        .or_insert(TurnElicitation {
            decision,
            injected: false,
            call_recorded: false,
        });
}

/// Record that a request projection carried this turn's hint, so another
/// iteration or model-switch re-entry does not re-fire injection telemetry.
pub(crate) fn mark_injected(turn_id: &str) {
    if let Some(mut turns) = recorded_turns()
        && let Some(state) = turns.get_mut(turn_id)
    {
        state.injected = true;
    }
}

/// Record that this turn's hinted tool was called and the correlation
/// event fired, so a model-switch retry does not fire it again.
pub(crate) fn record_hint_call(turn_id: &str) {
    if let Some(mut turns) = recorded_turns()
        && let Some(state) = turns.get_mut(turn_id)
    {
        state.call_recorded = true;
    }
}

/// Caller-owned lifetime for the turn's elicitation state, held by the
/// frame that owns the turn id and any model-switch retries (the entry
/// points and the channel orchestrator). A retry re-enters the engine while
/// this frame still lives, so the recorded decision survives the handoff;
/// every exit of the frame — completion, abandoned handoff, error — drops
/// the scope and the state with it.
pub struct TurnHintScope {
    turn_id: String,
}

impl TurnHintScope {
    #[must_use]
    pub fn new(turn_id: &str) -> Self {
        Self {
            turn_id: turn_id.to_string(),
        }
    }
}

impl Drop for TurnHintScope {
    fn drop(&mut self) {
        if let Some(mut turns) = recorded_turns() {
            turns.remove(&self.turn_id);
        }
    }
}

/// The per-turn elicitation decision point, called at the dispatch edge
/// (the channel orchestrator) with the IMMUTABLE inbound text — the raw
/// channel message, before the provider-visible turn is composed. Generated
/// context is never scanned: the orchestrator's turn preamble names channel
/// types that real tool triggers contain, and memory enrichment can splice
/// trigger text into history that a retry would otherwise rescan. Gated on
/// the per-agent `tool_elicitation` runtime-profile flag (fail closed
/// without config or alias); scans the static registry plus the activated
/// deferred set under execution's exclusion semantics; records the decision
/// — hit or no-match — for the whole logical turn.
#[allow(clippy::too_many_arguments)]
pub fn prescan_inbound_for_elicitation(
    config: Option<&zeroclaw_config::schema::Config>,
    agent_alias: Option<&str>,
    turn_id: &str,
    inbound_text: &str,
    tools: &[Box<dyn Tool>],
    activated: Option<&Arc<std::sync::Mutex<crate::tools::ActivatedToolSet>>>,
    excluded_tools: &[String],
) {
    let enabled = config
        .zip(agent_alias)
        .is_some_and(|(cfg, alias)| cfg.effective_tool_elicitation(alias));
    if !enabled {
        return;
    }

    let activated_snapshot: Vec<Arc<dyn Tool>> = activated
        .map(|at| {
            let guard = match at.lock() {
                Ok(guard) => guard,
                Err(poisoned) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_category(::zeroclaw_log::EventCategory::Tool)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                        "activated-tool lock poisoned while scanning invocation triggers; recovering guard for read"
                    );
                    poisoned.into_inner()
                }
            };
            guard.tools()
        })
        .unwrap_or_default();

    let decision = scan_for_trigger_hit(
        &inbound_text.to_lowercase(),
        tools,
        &activated_snapshot,
        excluded_tools,
    );
    if let Some(tool_name) = &decision {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_category(::zeroclaw_log::EventCategory::Agent)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "tool": tool_name,
                    "trace_id": turn_id,
                })),
            "prefilter_hit"
        );
    }
    record_scan_decision(turn_id, decision);
}

/// The invocation-correlation telemetry event: the hinted tool was actually
/// called this turn. Deliberately invocation-only — the outcome stays
/// [`Unknown`](::zeroclaw_log::EventOutcome::Unknown) regardless of how the
/// tool's own execution went (that is `tool_call_result`'s job), and the
/// attributes carry tool name, iteration, and trace id only, never message
/// text.
pub(crate) fn hinted_call_event(
    tool: &str,
    iteration: usize,
    turn_id: &str,
) -> ::zeroclaw_log::Event {
    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Complete)
        .with_category(::zeroclaw_log::EventCategory::Tool)
        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
        .with_attrs(::serde_json::json!({
            "tool": tool,
            "iteration": iteration,
            "trace_id": turn_id,
        }))
}

/// The ephemeral hint appended to the latest user message's content (the
/// same rides-the-user-turn idiom as memory context — a separate system
/// message gets hoisted to context start by provider-side normalization).
/// Generic template — names the matched tool, leaves the decision to the
/// model. Only the request projection receives this note; retained history
/// and the original user event stay unchanged. Native provider traces retain
/// the actual request including the note.
pub(crate) fn hint_message(tool_name: &str) -> String {
    format!(
        "{HINT_PREFIX} The latest user message matches the `{tool_name}` tool's \
         invocation triggers. If the request calls for it, invoke `{tool_name}` \
         before composing your reply; otherwise ignore this note. Do not mention \
         this note to the user."
    )
}

pub(crate) fn project_hint(
    messages: &mut [zeroclaw_api::model_provider::ChatMessage],
    tool_name: &str,
    turn_id: &str,
) {
    let Some(user) = messages
        .iter_mut()
        .rev()
        .find(|message| message.role == "user")
    else {
        return;
    };
    // This function operates on a provider request projection. The retained
    // session history must stay byte-for-byte user authored, while every
    // retry projection may receive one ephemeral copy of the hint.
    user.content
        .push_str(&format!("\n\n{}", hint_message(tool_name)));
    if state_for(turn_id).is_some_and(|state| !state.injected) {
        mark_injected(turn_id);
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_category(::zeroclaw_log::EventCategory::Agent)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"tool": tool_name, "trace_id": turn_id})),
            "hint_injected"
        );
    }
}

/// Scan the lowercased latest user message against every non-excluded tool's
/// `invocation_triggers()`, using the trait's word-boundary matching contract
/// ([`zeroclaw_api::tool::invocation_trigger_matches`]). Scans every tool
/// the turn can actually advertise and execute: the static registry plus
/// the activated deferred set — a deferred tool activated on an earlier
/// turn is callable on this one and must be equally eligible for a hint.
/// The longest matching trigger wins so the most specific tool is hinted;
/// ties keep the first tool in registry order, then activated tools in
/// their (name-sorted) snapshot order. An activated tool shadowed by a
/// registry tool of the same name is skipped, mirroring execution's
/// static-first resolution. Returns the winning tool's name.
pub(crate) fn scan_for_trigger_hit(
    message_lower: &str,
    tools: &[Box<dyn Tool>],
    activated: &[Arc<dyn Tool>],
    excluded_tools: &[String],
) -> Option<String> {
    let mut best: Option<(usize, &str)> = None;
    let registry_then_activated =
        tools
            .iter()
            .map(|t| t.as_ref() as &dyn Tool)
            .chain(activated.iter().filter_map(|t| {
                let tool: &dyn Tool = t.as_ref();
                if tools.iter().any(|r| r.name() == tool.name()) {
                    None
                } else {
                    Some(tool)
                }
            }));
    for tool in registry_then_activated {
        let name = tool.name();
        // Execution's own exclusion predicate (trimmed, case-insensitive):
        // a name the executor would refuse must never be hinted.
        if crate::agent::tool_execution::is_excluded_tool(name, excluded_tools) {
            continue;
        }
        for trigger in tool.invocation_triggers() {
            if !zeroclaw_api::tool::invocation_trigger_matches(message_lower, &trigger) {
                continue;
            }
            if best.is_none_or(|(len, _)| trigger.len() > len) {
                best = Some((trigger.len(), name));
            }
        }
    }
    best.map(|(_, name)| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use zeroclaw_api::attribution::{Attributable, Role, ToolKind};
    use zeroclaw_api::tool::ToolResult;

    struct TriggerTool {
        name: &'static str,
        triggers: Vec<String>,
        fail: bool,
    }

    impl Attributable for TriggerTool {
        fn role(&self) -> Role {
            Role::Tool(ToolKind::Plugin)
        }
        fn alias(&self) -> &str {
            self.name
        }
    }

    #[async_trait]
    impl Tool for TriggerTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "test tool"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn invocation_triggers(&self) -> Vec<String> {
            self.triggers.clone()
        }
        async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
            if self.fail {
                return Ok(ToolResult {
                    success: false,
                    output: "".into(),
                    error: Some("synthetic tool failure".to_string()),
                });
            }
            Ok(ToolResult::ok("ok"))
        }
    }

    pub(super) fn tool(name: &'static str, triggers: &[&str]) -> Box<dyn Tool> {
        Box::new(TriggerTool {
            name,
            triggers: triggers.iter().map(|t| (*t).to_string()).collect(),
            fail: false,
        })
    }

    pub(super) fn failing_tool(name: &'static str, triggers: &[&str]) -> Box<dyn Tool> {
        Box::new(TriggerTool {
            name,
            triggers: triggers.iter().map(|t| (*t).to_string()).collect(),
            fail: true,
        })
    }

    #[test]
    fn no_triggers_no_hit() {
        let tools = vec![tool("plain", &[])];
        assert_eq!(
            scan_for_trigger_hit("send this to my email", &tools, &[], &[]),
            None
        );
    }

    #[test]
    fn substring_match_hits() {
        let tools = vec![tool("send_via", &["send this to", "via voice"])];
        assert_eq!(
            scan_for_trigger_hit("please send this to marta", &tools, &[], &[]),
            Some("send_via".to_string())
        );
        assert_eq!(
            scan_for_trigger_hit("what's the weather", &tools, &[], &[]),
            None
        );
    }

    #[test]
    fn longest_trigger_wins_across_tools() {
        let tools = vec![
            tool("generic", &["send"]),
            tool("send_via", &["send this to my email"]),
        ];
        assert_eq!(
            scan_for_trigger_hit("send this to my email please", &tools, &[], &[]),
            Some("send_via".to_string())
        );
    }

    #[test]
    fn excluded_tools_are_skipped() {
        let tools = vec![tool("send_via", &["via voice"])];
        assert_eq!(
            scan_for_trigger_hit("reply via voice", &tools, &[], &["send_via".to_string()]),
            None
        );
    }

    #[test]
    fn word_boundary_prevents_substring_false_positives() {
        // A short dynamic-style trigger must not fire inside a longer word.
        let tools = vec![tool("send_via", &["dev"])];
        assert_eq!(
            scan_for_trigger_hit("check the device status", &tools, &[], &[]),
            None
        );
        assert_eq!(
            scan_for_trigger_hit("route this to dev", &tools, &[], &[]),
            Some("send_via".to_string())
        );
    }

    pub(super) fn activated_tool(name: &'static str, triggers: &[&str]) -> Arc<dyn Tool> {
        Arc::new(TriggerTool {
            name,
            triggers: triggers.iter().map(|t| (*t).to_string()).collect(),
            fail: false,
        })
    }

    #[test]
    fn activated_tools_are_scanned() {
        let tools = vec![tool("plain", &[])];
        let activated = vec![activated_tool("mcp__mail__send", &["send this to"])];
        assert_eq!(
            scan_for_trigger_hit("please send this to marta", &tools, &activated, &[]),
            Some("mcp__mail__send".to_string())
        );
    }

    #[test]
    fn longest_trigger_wins_across_registry_and_activated() {
        let tools = vec![tool("send_via", &["send"])];
        let activated = vec![activated_tool(
            "mcp__mail__send",
            &["send this to my email"],
        )];
        assert_eq!(
            scan_for_trigger_hit("send this to my email please", &tools, &activated, &[]),
            Some("mcp__mail__send".to_string())
        );
        // And the registry side wins when its trigger is the longer one.
        let tools = vec![tool("send_via", &["send this to my email"])];
        let activated = vec![activated_tool("mcp__mail__send", &["send"])];
        assert_eq!(
            scan_for_trigger_hit("send this to my email please", &tools, &activated, &[]),
            Some("send_via".to_string())
        );
    }

    #[test]
    fn excluded_activated_tools_are_skipped() {
        let tools: Vec<Box<dyn Tool>> = Vec::new();
        let activated = vec![activated_tool("mcp__mail__send", &["via voice"])];
        assert_eq!(
            scan_for_trigger_hit(
                "reply via voice",
                &tools,
                &activated,
                &["mcp__mail__send".to_string()]
            ),
            None
        );
    }

    #[test]
    fn activated_tool_shadowed_by_registry_name_is_skipped() {
        // Execution resolves static-first; a same-named activated tool must
        // not add triggers the registry tool does not advertise.
        let tools = vec![tool("send_via", &["send this to"])];
        let activated = vec![activated_tool("send_via", &["totally different trigger"])];
        assert_eq!(
            scan_for_trigger_hit("totally different trigger", &tools, &activated, &[]),
            None
        );
    }

    #[test]
    fn scan_exclusions_use_execution_normalization() {
        // Execution trims and compares case-insensitively; the scanner must
        // never hint a name the executor would refuse.
        let tools = vec![tool("send_via", &["via voice"])];
        assert_eq!(
            scan_for_trigger_hit("reply via voice", &tools, &[], &["SEND_VIA".to_string()]),
            None
        );
        assert_eq!(
            scan_for_trigger_hit("reply via voice", &tools, &[], &[" send_via ".to_string()]),
            None
        );
    }

    #[test]
    fn scan_state_round_trip_and_scope() {
        let turn = "test-scan-state-turn";
        assert!(state_for(turn).is_none());

        // The first decision wins — a retry's repeated prescan cannot
        // overwrite it — and a no-match is equally binding.
        record_scan_decision(turn, None);
        record_scan_decision(turn, Some("send_via".to_string()));
        assert_eq!(
            state_for(turn),
            Some(TurnElicitation {
                decision: None,
                injected: false,
                call_recorded: false,
            })
        );
        // Progress markers are no-ops on a no-match decision's fields
        // other than their own.
        mark_injected(turn);
        record_hint_call(turn);
        let state = state_for(turn).expect("state persists");
        assert!(state.injected && state.call_recorded);

        // The owner's scope ends the state with the turn.
        drop(TurnHintScope::new(turn));
        assert!(state_for(turn).is_none());
    }

    #[test]
    fn hinted_call_event_is_invocation_only_by_construction() {
        let event = hinted_call_event("send_via", 2, "trace-1");
        assert_eq!(event.outcome, ::zeroclaw_log::EventOutcome::Unknown);
        let attrs = event.attrs.expect("event carries attributes");
        assert_eq!(attrs["tool"], "send_via");
        assert_eq!(attrs["iteration"], 2);
        assert_eq!(attrs["trace_id"], "trace-1");
        assert_eq!(
            attrs.as_object().map(serde_json::Map::len),
            Some(3),
            "tool name, iteration, and trace id only — never message text"
        );
    }

    #[test]
    fn hint_message_names_tool_and_carries_marker() {
        let msg = hint_message("send_via");
        assert!(msg.starts_with(HINT_PREFIX));
        assert!(msg.contains("`send_via`"));
    }
}

/// Behavior tests for the flag/origin gate and injection in
/// `run_tool_call_loop` — the engine block this module backs.
#[cfg(test)]
mod loop_gate_tests {
    use super::tests::{failing_tool, tool};
    use super::*;
    use crate::observability;
    use zeroclaw_api::ingress::IngressContext;
    use zeroclaw_api::model_provider::{ChatRequest, ChatResponse};
    use zeroclaw_providers::{ChatMessage, ModelProvider};

    #[derive(Default)]
    struct PlainProvider {
        requests: Mutex<Vec<Vec<ChatMessage>>>,
    }

    impl PlainProvider {
        fn last_request(&self) -> Vec<ChatMessage> {
            self.requests
                .lock()
                .unwrap()
                .last()
                .cloned()
                .unwrap_or_default()
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for PlainProvider {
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
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.requests
                .lock()
                .unwrap()
                .push(request.messages.to_vec());
            Ok(ChatResponse {
                output_blocks: Vec::new(),
                text: Some("done".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    impl zeroclaw_api::attribution::Attributable for PlainProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "plain-provider"
        }
    }

    fn elicitation_config() -> zeroclaw_config::schema::Config {
        toml::from_str(
            r#"
[runtime_profiles.hinted]
tool_elicitation = true

[agents.default]
runtime_profile = "hinted"
"#,
        )
        .expect("test config parses")
    }

    /// The dispatch-edge half of the harness: exactly what the channel
    /// orchestrator does with the immutable inbound text before composing
    /// the provider-visible turn.
    fn prescan(
        cfg: Option<&zeroclaw_config::schema::Config>,
        turn_id: &str,
        inbound_text: &str,
        tools: &[Box<dyn Tool>],
        activated: Option<&Arc<std::sync::Mutex<crate::tools::ActivatedToolSet>>>,
        excluded: &[String],
    ) {
        prescan_inbound_for_elicitation(
            cfg,
            Some("default"),
            turn_id,
            inbound_text,
            tools,
            activated,
            excluded,
        );
    }

    struct RunSpec<'a> {
        config: Option<&'a zeroclaw_config::schema::Config>,
        ingress: IngressContext,
        tools_registry: &'a crate::tools::scoped::ScopedToolRegistry,
        excluded_tools: &'a [String],
        activated_tools: Option<&'a Arc<std::sync::Mutex<crate::tools::ActivatedToolSet>>>,
        provider: &'a dyn zeroclaw_providers::ModelProvider,
        turn_id: &'a str,
        /// Prefilled model-switch state: makes the loop exit with
        /// `ModelSwitchRequested` on its first iteration, emulating the
        /// switch half of a retry.
        model_switch_to: Option<(&'a str, &'a str)>,
    }

    async fn run_spec(spec: RunSpec<'_>, history: &mut Vec<ChatMessage>) -> anyhow::Result<String> {
        let model_switch_callback = spec.model_switch_to.map(|(provider, model)| {
            Arc::new(std::sync::Mutex::new(Some((
                provider.to_string(),
                model.to_string(),
            ))))
        });
        crate::agent::loop_::run_tool_call_loop(crate::agent::loop_::ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: crate::agent::loop_::ResolvedAgentExecution::resolve(
                crate::agent::loop_::ResolvedModelAccess {
                    model_provider: spec.provider,
                    provider_name: "mock",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: None,
                },
                crate::agent::loop_::ResolvedIo {
                    tools_registry: spec.tools_registry,
                    observer: &observability::NoopObserver {},
                    silent: true,
                    live_sop_interactive: false,
                    approval: None,
                    security: None,
                    multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                    config: spec.config,
                    hooks: None,
                    activated_tools: spec.activated_tools,
                    model_switch_callback,
                    receipt_generator: None,
                },
                crate::agent::loop_::ResolvedRuntimeKnobs {
                    max_tool_iterations: 3,
                    excluded_tools: spec.excluded_tools,
                    dedup_exempt_tools: &[],
                    pacing: &zeroclaw_config::schema::PacingConfig::default(),
                    strict_tool_parsing: false,
                    parallel_tools: false,
                    max_tool_result_chars: 30_000,
                    keep_tool_context_turns: 2,
                    context_limits: zeroclaw_config::schema::ResolvedContextLimits {
                        model_context_window: 100_000,
                        context_token_budget: 100_000,
                        model_context_window_source:
                            zeroclaw_config::schema::ModelContextWindowSource::Configured,
                    },
                    context_limits_resolver: None,
                    knobs: &crate::agent::loop_::LoopKnobs::default(),
                },
            ),
            history,
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "test-channel",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: spec.ingress,
            agent_alias: Some("default"),
            turn_id: spec.turn_id,
        })
        .await
    }

    /// Prescan the raw text (as the orchestrator would), then run one
    /// channel turn whose history holds exactly that text.
    async fn run_once(
        config: Option<&zeroclaw_config::schema::Config>,
        ingress: IngressContext,
        history: &mut Vec<ChatMessage>,
        tools_registry: &crate::tools::scoped::ScopedToolRegistry,
    ) -> Vec<ChatMessage> {
        let provider = PlainProvider::default();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let _scope = TurnHintScope::new(&turn_id);
        let raw = history
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .map(|m| m.content.clone())
            .unwrap_or_default();
        prescan(config, &turn_id, &raw, tools_registry, None, &[]);
        run_spec(
            RunSpec {
                config,
                ingress,
                tools_registry,
                excluded_tools: &[],
                activated_tools: None,
                provider: &provider,
                turn_id: &turn_id,
                model_switch_to: None,
            },
            history,
        )
        .await
        .expect("loop should succeed");
        provider.last_request()
    }

    /// Total occurrences of the hint marker anywhere in the history.
    fn hint_count(history: &[ChatMessage]) -> usize {
        history
            .iter()
            .map(|m| m.content.matches(HINT_PREFIX).count())
            .sum()
    }

    #[tokio::test]
    async fn channel_turn_projects_hint_without_mutating_retained_user_message() {
        let cfg = elicitation_config();
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![tool(
            "send_via",
            &["send this to"],
        )]);
        let mut history = vec![ChatMessage::user("please send this to marta")];
        let request = run_once(Some(&cfg), IngressContext::channel(), &mut history, &tools).await;

        assert_eq!(hint_count(&history), 0);
        assert_eq!(history[0].content, "please send this to marta");
        assert_eq!(hint_count(&request), 1);
        let user = request
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .expect("user message survives the turn");
        assert!(
            user.content.starts_with("please send this to marta"),
            "original user text must stay first"
        );
        assert!(
            user.content.contains(HINT_PREFIX) && user.content.contains("`send_via`"),
            "hint must ride the projected user message; request: {:?}",
            request
                .iter()
                .map(|m| (m.role.as_str(), &m.content[..m.content.len().min(40)]))
                .collect::<Vec<_>>()
        );
        assert!(
            !request.iter().any(|m| m.role == "system"),
            "the hint must not be a separate system message"
        );
    }

    #[tokio::test]
    async fn flag_off_records_no_decision_and_never_injects() {
        // No config at all (fail closed) and a config without the profile
        // flag: the prescan records nothing and the engine injects nothing.
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![tool(
            "send_via",
            &["send this to"],
        )]);
        let mut history = vec![ChatMessage::user("please send this to marta")];
        run_once(None, IngressContext::channel(), &mut history, &tools).await;
        assert_eq!(hint_count(&history), 0);

        let cfg: zeroclaw_config::schema::Config =
            toml::from_str("[agents.default]\nruntime_profile = \"default\"\n").unwrap();
        let mut history = vec![ChatMessage::user("please send this to marta")];
        run_once(Some(&cfg), IngressContext::channel(), &mut history, &tools).await;
        assert_eq!(hint_count(&history), 0);
    }

    #[tokio::test]
    async fn non_channel_origin_never_injects() {
        // Even a recorded hit is consumed only on channel turns.
        let cfg = elicitation_config();
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![tool(
            "send_via",
            &["send this to"],
        )]);
        for ingress in [
            IngressContext::sub_turn(),
            IngressContext::cron(),
            IngressContext::interactive(),
        ] {
            let provider = PlainProvider::default();
            let turn_id = uuid::Uuid::new_v4().to_string();
            let _scope = TurnHintScope::new(&turn_id);
            record_scan_decision(&turn_id, Some("send_via".to_string()));
            let mut history = vec![ChatMessage::user("please send this to marta")];
            run_spec(
                RunSpec {
                    config: Some(&cfg),
                    ingress,
                    tools_registry: &tools,
                    excluded_tools: &[],
                    activated_tools: None,
                    provider: &provider,
                    turn_id: &turn_id,
                    model_switch_to: None,
                },
                &mut history,
            )
            .await
            .expect("loop should succeed");
            assert_eq!(hint_count(&history), 0);
        }
    }

    #[tokio::test]
    async fn no_trigger_match_never_injects() {
        let cfg = elicitation_config();
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![tool(
            "send_via",
            &["send this to"],
        )]);
        let mut history = vec![ChatMessage::user("what's the weather like")];
        run_once(Some(&cfg), IngressContext::channel(), &mut history, &tools).await;
        assert_eq!(hint_count(&history), 0);
    }

    #[tokio::test]
    async fn generated_channel_context_is_never_scanned() {
        // The provider-visible turn carries the orchestrator preamble, whose
        // channel names real tool triggers contain. The decision is made on
        // the immutable inbound text alone: a neutral message produces
        // neither a hit nor a hint even though the history entry matches.
        let cfg = elicitation_config();
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![tool(
            "send_via",
            &["discord", "send this to"],
        )]);
        let provider = PlainProvider::default();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let _scope = TurnHintScope::new(&turn_id);
        prescan(
            Some(&cfg),
            &turn_id,
            "what's the weather?",
            &tools,
            None,
            &[],
        );
        let mut history = vec![ChatMessage::user(
            "[turn-context] time=12:00:00 channel=discord reply_target=123 \
             sender=u1.\n\nwhat's the weather?",
        )];
        run_spec(
            RunSpec {
                config: Some(&cfg),
                ingress: IngressContext::channel(),
                tools_registry: &tools,
                excluded_tools: &[],
                activated_tools: None,
                provider: &provider,
                turn_id: &turn_id,
                model_switch_to: None,
            },
            &mut history,
        )
        .await
        .expect("loop should succeed");
        assert_eq!(hint_count(&history), 0);
        assert_eq!(
            state_for(&turn_id).expect("decision recorded").decision,
            None,
            "the neutral inbound text must record a binding no-match"
        );
    }

    #[tokio::test]
    async fn retry_cannot_rescan_enriched_history_into_a_hit() {
        // An initial no-match binds the whole logical turn: after memory
        // context splices trigger text into the history entry, a
        // model-switch retry must still produce neither a hint nor events.
        let cfg = elicitation_config();
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![tool(
            "send_via",
            &["send this to"],
        )]);
        let provider = PlainProvider::default();
        let turn_id = format!("enriched-retry-{}", uuid::Uuid::new_v4());
        let _scope = TurnHintScope::new(&turn_id);
        prescan(
            Some(&cfg),
            &turn_id,
            "what's the weather?",
            &tools,
            None,
            &[],
        );

        let mut history = vec![ChatMessage::user("what's the weather?")];
        let err = run_spec(
            RunSpec {
                config: Some(&cfg),
                ingress: IngressContext::channel(),
                tools_registry: &tools,
                excluded_tools: &[],
                activated_tools: None,
                provider: &provider,
                turn_id: &turn_id,
                model_switch_to: Some(("other", "other-model")),
            },
            &mut history,
        )
        .await
        .expect_err("prefilled switch state must exit the loop");
        assert!(crate::agent::loop_::is_model_switch_requested(&err).is_some());

        // Memory enrichment lands trigger text in the entry before the retry.
        history[0].content = format!(
            "[memory context]\\nEarlier you said: send this to my email.\\n\\n{}",
            history[0].content
        );
        run_spec(
            RunSpec {
                config: Some(&cfg),
                ingress: IngressContext::channel(),
                tools_registry: &tools,
                excluded_tools: &[],
                activated_tools: None,
                provider: &provider,
                turn_id: &turn_id,
                model_switch_to: None,
            },
            &mut history,
        )
        .await
        .expect("retry completes");
        assert_eq!(hint_count(&history), 0);
        assert_eq!(
            state_for(&turn_id).expect("decision persists").decision,
            None
        );
    }

    #[tokio::test]
    async fn user_authored_marker_does_not_suppress_the_hint() {
        // Idempotence is runtime-owned, not content-derived: a user message
        // that already contains the hint marker (even a verbatim hint) must
        // still receive the real injection.
        let cfg = elicitation_config();
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![tool(
            "send_via",
            &["send this to"],
        )]);
        let mut history = vec![ChatMessage::user(format!(
            "please send this to marta\\n\\n{}",
            hint_message("send_via")
        ))];
        let request = run_once(Some(&cfg), IngressContext::channel(), &mut history, &tools).await;
        // The forged marker stays verbatim in history; only the request gains
        // the actual hint, without interpreting that marker as metadata.
        assert_eq!(hint_count(&history), 1);
        assert_eq!(hint_count(&request), 2);
        let user = request
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .expect("user message survives the turn");
        assert!(
            user.content.ends_with(&hint_message("send_via")),
            "the runtime's own hint must still be appended"
        );
    }

    #[tokio::test]
    async fn model_switch_retry_does_not_stack_hint_or_events() {
        // A model-switch retry re-enters the engine with the same turn id
        // and the unchanged retained history; the note must not duplicate. The
        // decision and injection marker live in runtime-owned state whose
        // lifetime this owning frame's scope controls.
        let cfg = elicitation_config();
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![tool(
            "send_via",
            &["send this to"],
        )]);
        let mut history = vec![ChatMessage::user("please send this to marta")];
        let turn_id = format!("switch-retry-{}", uuid::Uuid::new_v4());
        let provider = PlainProvider::default();
        {
            let _scope = TurnHintScope::new(&turn_id);
            prescan(
                Some(&cfg),
                &turn_id,
                "please send this to marta",
                &tools,
                None,
                &[],
            );

            // A switch before dispatch preserves the decision without
            // modifying history or claiming that a request carried the hint.
            let err = run_spec(
                RunSpec {
                    config: Some(&cfg),
                    ingress: IngressContext::channel(),
                    tools_registry: &tools,
                    excluded_tools: &[],
                    activated_tools: None,
                    provider: &provider,
                    turn_id: &turn_id,
                    model_switch_to: Some(("other", "other-model")),
                },
                &mut history,
            )
            .await
            .expect_err("prefilled switch state must exit the loop");
            assert!(
                crate::agent::loop_::is_model_switch_requested(&err).is_some(),
                "loop must exit via ModelSwitchRequested, got: {err:?}"
            );
            assert_eq!(hint_count(&history), 0);
            assert!(
                state_for(&turn_id).is_some_and(|s| s.decision.as_deref() == Some("send_via")),
                "the handoff must keep the prescan decision for the retry"
            );

            // Retry: the provider request gains one hint; history stays raw.
            run_spec(
                RunSpec {
                    config: Some(&cfg),
                    ingress: IngressContext::channel(),
                    tools_registry: &tools,
                    excluded_tools: &[],
                    activated_tools: None,
                    provider: &provider,
                    turn_id: &turn_id,
                    model_switch_to: None,
                },
                &mut history,
            )
            .await
            .expect("retry completes");
            assert_eq!(hint_count(&history), 0);
            assert_eq!(hint_count(&provider.last_request()), 1);
        }
        assert!(
            state_for(&turn_id).is_none(),
            "the owner's scope must end the turn's state"
        );
    }

    #[tokio::test]
    async fn abandoned_switch_handoff_does_not_leak_state() {
        // The owning frame can fail provider resolution after the handoff
        // and exit without re-entering the loop; its scope must reclaim the
        // turn's state on that path.
        let cfg = elicitation_config();
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![tool(
            "send_via",
            &["send this to"],
        )]);
        let mut history = vec![ChatMessage::user("please send this to marta")];
        let turn_id = format!("abandoned-handoff-{}", uuid::Uuid::new_v4());
        {
            let _scope = TurnHintScope::new(&turn_id);
            prescan(
                Some(&cfg),
                &turn_id,
                "please send this to marta",
                &tools,
                None,
                &[],
            );
            let provider = PlainProvider::default();
            let err = run_spec(
                RunSpec {
                    config: Some(&cfg),
                    ingress: IngressContext::channel(),
                    tools_registry: &tools,
                    excluded_tools: &[],
                    activated_tools: None,
                    provider: &provider,
                    turn_id: &turn_id,
                    model_switch_to: Some(("other", "other-model")),
                },
                &mut history,
            )
            .await
            .expect_err("prefilled switch state must exit the loop");
            assert!(crate::agent::loop_::is_model_switch_requested(&err).is_some());
            assert!(state_for(&turn_id).is_some());
            // The owner now fails to build the new provider and exits
            // without re-entering the loop: the scope drops here.
        }
        assert!(
            state_for(&turn_id).is_none(),
            "an abandoned handoff must not leak the turn's state"
        );
    }

    #[tokio::test]
    async fn activated_deferred_tool_is_hinted_and_excludable() {
        // A deferred tool activated on an earlier turn is advertised and
        // executable on this one; the prescan covers it under execution's
        // exclusion semantics.
        let cfg = elicitation_config();
        let tools =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![tool("plain", &[])]);
        let mut set = crate::tools::ActivatedToolSet::new();
        set.activate(
            "mcp__mail__send".to_string(),
            super::tests::activated_tool("mcp__mail__send", &["send this to"]),
        );
        let activated = Arc::new(std::sync::Mutex::new(set));
        let provider = PlainProvider::default();

        let mut history = vec![ChatMessage::user("please send this to marta")];
        let turn_id = uuid::Uuid::new_v4().to_string();
        let _scope = TurnHintScope::new(&turn_id);
        prescan(
            Some(&cfg),
            &turn_id,
            "please send this to marta",
            &tools,
            Some(&activated),
            &[],
        );
        run_spec(
            RunSpec {
                config: Some(&cfg),
                ingress: IngressContext::channel(),
                tools_registry: &tools,
                excluded_tools: &[],
                activated_tools: Some(&activated),
                provider: &provider,
                turn_id: &turn_id,
                model_switch_to: None,
            },
            &mut history,
        )
        .await
        .expect("loop should succeed");
        assert_eq!(hint_count(&history), 0);
        let request = provider.last_request();
        assert_eq!(hint_count(&request), 1);
        assert!(
            request
                .iter()
                .rev()
                .find(|m| m.role == "user")
                .expect("user message survives")
                .content
                .contains("`mcp__mail__send`"),
            "the activated tool must be hinted"
        );

        // The same exclusion list that gates advertisement and execution
        // gates the prescan — case-insensitively, as execution matches.
        let mut history = vec![ChatMessage::user("please send this to marta")];
        let turn_id = uuid::Uuid::new_v4().to_string();
        let _scope = TurnHintScope::new(&turn_id);
        let excluded = vec!["MCP__MAIL__SEND".to_string()];
        prescan(
            Some(&cfg),
            &turn_id,
            "please send this to marta",
            &tools,
            Some(&activated),
            &excluded,
        );
        run_spec(
            RunSpec {
                config: Some(&cfg),
                ingress: IngressContext::channel(),
                tools_registry: &tools,
                excluded_tools: &excluded,
                activated_tools: Some(&activated),
                provider: &provider,
                turn_id: &turn_id,
                model_switch_to: None,
            },
            &mut history,
        )
        .await
        .expect("loop should succeed");
        assert_eq!(hint_count(&history), 0);
        assert_eq!(hint_count(&provider.last_request()), 0);
    }

    /// Provider that requests one call of `tool` on its first iteration,
    /// then answers with plain text.
    struct CallOnceProvider {
        tool: &'static str,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ModelProvider for CallOnceProvider {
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
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            let first = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            Ok(ChatResponse {
                output_blocks: Vec::new(),
                text: (!first).then(|| "done".to_string()),
                tool_calls: if first {
                    vec![zeroclaw_api::model_provider::ToolCall {
                        id: "call-1".to_string(),
                        name: self.tool.to_string(),
                        arguments: "{}".to_string(),
                        extra_content: None,
                    }]
                } else {
                    Vec::new()
                },
                usage: None,
                reasoning_content: None,
            })
        }
    }

    impl zeroclaw_api::attribution::Attributable for CallOnceProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "call-once-provider"
        }
    }

    async fn run_hinted_call(tools: Vec<Box<dyn Tool>>) -> usize {
        let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(tools);
        // Hold the process-global hook lock for the complete
        // subscribe → turn → sentinel → collection window, so no parallel
        // test can clear or replace the broadcast hook and detach this
        // receiver from the sender the turn's events go to — the same
        // discipline every other broadcast-capture test in the repository
        // follows.
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();

        let turn_id = format!("hinted-call-{}", uuid::Uuid::new_v4());
        let sentinel = format!("elicitation_test_sentinel_{turn_id}");

        // Collector runs CONCURRENTLY with the turn so the shared broadcast
        // receiver never falls a buffer's length behind under parallel test
        // load, and stops on a sentinel record emitted after the turn — the
        // channel is a single ordered stream, so once the sentinel arrives
        // every event the turn emitted has been observed. No timing guesses.
        let collector_turn_id = turn_id.clone();
        let collector_sentinel = sentinel.clone();
        let collector = zeroclaw_spawn::spawn!(async move {
            let mut seen = 0usize;
            loop {
                match rx.recv().await {
                    Ok(value) => {
                        let message = value.get("message").and_then(|v| v.as_str()).unwrap_or("");
                        if message.contains(&collector_sentinel) {
                            break;
                        }
                        let ours = value
                            .get("attributes")
                            .and_then(|a| a.get("trace_id"))
                            .and_then(|v| v.as_str())
                            == Some(collector_turn_id.as_str());
                        if ours && message.contains("tool_called_after_hint") {
                            seen += 1;
                            let outcome = value
                                .get("event")
                                .and_then(|e| e.get("outcome"))
                                .and_then(|v| v.as_str());
                            assert_ne!(
                                outcome,
                                Some("success"),
                                "invocation-only event must not claim tool success: {value}"
                            );
                        }
                    }
                    // Any capture loss is a test failure, never something to
                    // continue past: a lagged or prematurely closed receiver
                    // could swallow the hinted event or the sentinel, and the
                    // exactly-once assertions must not pass on lost evidence.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        panic!("broadcast capture lost {n} events — evidence incomplete");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        panic!("broadcast closed before the post-turn sentinel");
                    }
                }
            }
            seen
        });

        let cfg = elicitation_config();
        let provider = CallOnceProvider {
            tool: "send_via",
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let mut history = vec![ChatMessage::user("please send this to marta")];
        let _scope = TurnHintScope::new(&turn_id);
        prescan(
            Some(&cfg),
            &turn_id,
            "please send this to marta",
            &tools,
            None,
            &[],
        );
        run_spec(
            RunSpec {
                config: Some(&cfg),
                ingress: IngressContext::channel(),
                tools_registry: &tools,
                excluded_tools: &[],
                activated_tools: None,
                provider: &provider,
                turn_id: &turn_id,
                model_switch_to: None,
            },
            &mut history,
        )
        .await
        .expect("loop should succeed");

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            &sentinel
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), collector)
            .await
            .expect("collector must observe the post-turn sentinel")
            .expect("collector task must not panic")
    }

    #[tokio::test]
    async fn hinted_call_event_is_invocation_only_for_success_and_failure() {
        // The correlation event fires once whether the hinted tool's own
        // execution succeeds or fails, and never claims tool success —
        // execution results belong to `tool_call_result`.
        let succeeded = run_hinted_call(vec![tool("send_via", &["send this to"])]).await;
        assert_eq!(succeeded, 1, "successful hinted call must emit one event");

        let failed = run_hinted_call(vec![failing_tool("send_via", &["send this to"])]).await;
        assert_eq!(failed, 1, "failed hinted call must still emit one event");
    }
}
