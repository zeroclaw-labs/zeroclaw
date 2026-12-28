//! The resolved per-agent execution context the turn engine requires.

use std::sync::{Arc, Mutex};

use zeroclaw_api::model_provider::{ChatRequest, ChatResponse, SemanticEmptyTerminalCompletion};
use zeroclaw_config::schema::{MultimodalConfig, PacingConfig, ResolvedContextLimits};
use zeroclaw_providers::dispatch::{
    AccountedAttempt, AccountedCallReport, AccountedChatScope, with_exact_dispatch_route,
};
use zeroclaw_providers::{ModelProvider, ProviderDispatch, multimodal};

use super::{ContextLimitsResolver, LoopKnobs, ModelSwitchCallback};
use crate::agent::tool_receipts::ReceiptGenerator;
use crate::approval::ApprovalManager;
use crate::hooks::HookRunner;
use crate::observability::Observer;
use crate::security::SecurityPolicy;
use crate::tools::ActivatedToolSet;
use crate::tools::scoped::ScopedToolRegistry;

/// Normal exits hand all attempts to the settlement owner. If an outer
/// timeout drops this call, settle finished attempts and observed usage
/// with the cost context captured before polling the provider.
pub(crate) struct ProviderCallHandoff<'a> {
    scope: &'a AccountedChatScope,
    cost_context: Option<crate::agent::cost::ToolLoopCostTrackingContext>,
    session_key: Option<String>,
}

impl<'a> ProviderCallHandoff<'a> {
    pub(crate) fn new(scope: &'a AccountedChatScope) -> Self {
        use crate::agent::cost::{TOOL_LOOP_COST_TRACKING_CONTEXT, TOOL_LOOP_TURN_USAGE};
        let cost_context = TOOL_LOOP_COST_TRACKING_CONTEXT
            .try_with(Clone::clone)
            .ok()
            .flatten()
            .map(|mut context| {
                if let Some(usage) = TOOL_LOOP_TURN_USAGE.try_with(Clone::clone).ok().flatten() {
                    context.turn_usage = usage;
                }
                context
            });
        Self {
            scope,
            cost_context,
            session_key: zeroclaw_api::TOOL_LOOP_SESSION_KEY
                .try_with(Clone::clone)
                .ok()
                .flatten(),
        }
    }

    pub(crate) fn take(mut self) -> AccountedCallReport {
        self.cost_context = None;
        self.scope.take()
    }
}

impl Drop for ProviderCallHandoff<'_> {
    fn drop(&mut self) {
        use crate::agent::cost::{
            TOOL_LOOP_COST_TRACKING_CONTEXT, TOOL_LOOP_TURN_USAGE, settle_provider_attempts,
        };
        let Some(context) = self.cost_context.take() else {
            return;
        };
        let report = self.scope.take();
        let attempts = report.attempts();
        if attempts.is_empty() {
            return;
        }
        TOOL_LOOP_COST_TRACKING_CONTEXT.sync_scope(Some(context), || {
            TOOL_LOOP_TURN_USAGE.sync_scope(None, || {
                zeroclaw_api::TOOL_LOOP_SESSION_KEY.sync_scope(self.session_key.take(), || {
                    settle_provider_attempts(attempts, None);
                });
            });
        });
    }
}

/// The resolved model binding: which provider, model, and temperature a turn
/// uses. The base layer any LLM call needs; [`ResolvedAgentExecution`] composes
/// it. Field names mirror the engine's former flat fields so the loop body is
/// unchanged after destructuring.
pub struct ResolvedModelAccess<'a> {
    pub model_provider: &'a dyn ModelProvider,
    /// Provider profile that actually serves this request.
    pub provider_name: &'a str,
    /// Model that actually serves this request.
    pub model: &'a str,
    /// Selector sent to `model_provider`. Routed providers may require a
    /// `hint:<name>` selector even though `model` records the resolved model.
    pub dispatch_model: &'a str,
    pub temperature: Option<f64>,
}

/// Carry the selected model only when the accepted attempt cannot itself
/// supply a request address. Both identities come from the same dispatch.
pub(super) fn accepted_route_model(
    route: Option<&zeroclaw_providers::dispatch::AcceptedRoute>,
    attempt: Option<&AccountedAttempt>,
) -> Option<String> {
    attempt
        .filter(|a| !a.is_model_attributed())
        .and(route)
        .map(|r| r.model().to_owned())
}

/// Owned per-attempt usage summary for a finished `run_model_query` call.
/// The seam settles costs but owns no event sink, so callers that do (the
/// max-iteration summary path) project these as `TurnEvent::Usage` to keep
/// the gateway ledger complete.
#[derive(Debug, Clone)]
pub struct SettledAttemptSummary {
    pub provider_ref: String,
    pub model: String,
    /// Follow-up model for an accepted attempt without model attribution.
    pub accepted_route_model: Option<String>,
    pub input_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub accepted: bool,
    /// Display-only estimate of the summary request's input tokens, set by
    /// the caller when the provider omitted `input_tokens`. Rejected attempts
    /// leave this `None`; accounting reads only `input_tokens`.
    pub estimated_input_tokens: Option<u64>,
}

/// Append summaries for the usage-bearing subset of `attempts` as rejected
/// (`accepted: false`) leaves. Costs are computed without touching the
/// accumulators — the caller already settled them.
fn extend_rejected_summaries(out: &mut Vec<SettledAttemptSummary>, attempts: &[AccountedAttempt]) {
    for billable in crate::agent::cost::billable_provider_attempts(attempts) {
        out.push(SettledAttemptSummary {
            provider_ref: billable.attempt.provider_ref().to_string(),
            model: billable.attempt.model().to_string(),
            accepted_route_model: None,
            input_tokens: billable.usage.input_tokens,
            cached_input_tokens: billable.usage.cached_input_tokens,
            output_tokens: billable.usage.output_tokens,
            cost_usd: crate::agent::cost::compute_attempt_cost_usd(
                billable.attempt,
                billable.usage,
            ),
            accepted: false,
            estimated_input_tokens: None,
        });
    }
}

impl ResolvedModelAccess<'_> {
    pub async fn run_model_query(
        &self,
        request: ChatRequest<'_>,
        settled_out: &mut Vec<SettledAttemptSummary>,
    ) -> anyhow::Result<ChatResponse> {
        // Fail closed before spending a provider call when the enclosing turn's
        // cost budget is already exhausted. No-op when unscoped.
        crate::agent::turn::provider_call::enforce_tool_loop_budget()?;
        // This one-shot seam does not run the full multimodal preparation
        // (`prepare_messages_for_provider`): callers that want images in the
        // request normalize before calling, and the max-iteration graceful
        // summary does. As a fail-closed backstop for every other caller,
        // loadable audio markers are replaced with a placeholder here, and
        // image references that are not inline `data:` URIs are dropped the
        // same way: a path or URL marker in a legacy body becomes a
        // placeholder, while a declared carrier keeps its body verbatim and
        // loses only the undeliverable attachments from its declared list.
        // Both helpers borrow the input untouched when clean.
        let ChatRequest {
            messages,
            tools,
            thinking_level,
            thinking,
        } = request;
        let sanitized = multimodal::sanitize_audio_markers(messages);
        let sanitized = multimodal::sanitize_image_markers(&sanitized);
        let request = ChatRequest {
            messages: &sanitized,
            tools,
            thinking_level,
            thinking,
        };
        let dispatcher = ProviderDispatch::from_ref(self.model_provider);
        let scope = AccountedChatScope::new();
        let mut unsettled = crate::agent::cost::SettleIfDropped::new(&scope);
        let result = scope
            // The route identity records the model that actually serves this
            // request, while the dispatch call keeps the provider-facing
            // selector: a routed provider may need `hint:<name>` even though
            // `model` already records the resolved model behind that hint.
            .scope(with_exact_dispatch_route(
                self.provider_name.to_string(),
                self.model.to_string(),
                dispatcher.chat(request, self.dispatch_model, self.temperature),
            ))
            .await;
        unsettled.disarm();
        if result.is_ok() {
            scope.mark_logical_success();
        }
        let accounting = scope.take();

        let attempts = accounting.attempts();

        let accepted_route = accounting.accepted_route().cloned();
        let accepted_attempt = accepted_route.as_ref().and_then(|_| attempts.last());
        let (served_provider, served_model) = accepted_route
            .as_ref()
            .map(|route| (route.provider_ref().to_string(), route.model().to_string()))
            .unwrap_or_else(|| (self.provider_name.to_string(), self.model.to_string()));
        let (accounted_provider, accounted_model) = accepted_attempt
            .map(|attempt| (attempt.provider_ref(), attempt.model()))
            .unwrap_or((&served_provider, &served_model));
        match result {
            Ok(response) => {
                // A terminal response without final text or tools was billed
                // but cannot be accepted. Keep it out of context-window fill
                // and successful response telemetry before returning its typed
                // cause to every one-shot caller.
                if response.is_semantically_empty_terminal() {
                    crate::agent::cost::settle_provider_attempts(attempts, None);
                    extend_rejected_summaries(settled_out, attempts);
                    return Err(anyhow::Error::new(SemanticEmptyTerminalCompletion));
                }
                let accepted_route_model =
                    accepted_route_model(accepted_route.as_ref(), accepted_attempt);
                zeroclaw_providers::dispatch::commit_accepted_provider_route(accepted_route);
                crate::agent::cost::settle_provider_attempts(
                    &attempts[..attempts.len().saturating_sub(1)],
                    None,
                );
                extend_rejected_summaries(
                    settled_out,
                    &attempts[..attempts.len().saturating_sub(1)],
                );
                // Only a semantically valid result controls accepted context
                // usage and successful response telemetry.
                let accepted_cost_usd = response.usage.as_ref().and_then(|usage| {
                    crate::agent::cost::record_accepted_attempt_cost_usage(
                        accounted_provider,
                        accounted_model,
                        usage,
                        accepted_attempt,
                    )
                    .map(|(_, cost_usd)| cost_usd)
                });
                // The accepted leaf is always projected (even usage-less, so
                // terminal identity stays coherent); the caller emits it with
                // `accepted: true`.
                settled_out.push(SettledAttemptSummary {
                    provider_ref: accounted_provider.to_string(),
                    model: accounted_model.to_string(),
                    accepted_route_model,
                    input_tokens: response.usage.as_ref().and_then(|usage| usage.input_tokens),
                    cached_input_tokens: response
                        .usage
                        .as_ref()
                        .and_then(|usage| usage.cached_input_tokens),
                    output_tokens: response
                        .usage
                        .as_ref()
                        .and_then(|usage| usage.output_tokens),
                    cost_usd: accepted_cost_usd,
                    accepted: true,
                    // The caller (max_iter) fills this from the summary
                    // request's message history when the provider omitted
                    // `input_tokens`, so the context meter keeps its numerator
                    // after the final-summary event.
                    estimated_input_tokens: None,
                });
                Ok(response)
            }
            Err(error) => {
                crate::agent::cost::settle_provider_attempts(attempts, None);
                extend_rejected_summaries(settled_out, attempts);
                Err(error)
            }
        }
    }
}

pub struct ResolvedAgentExecution<'a> {
    /// Provider + model + temperature.
    pub model_access: ResolvedModelAccess<'a>,
    /// The tools available this turn, sealed as a [`ScopedToolRegistry`] so the
    /// engine can only be handed a registry minted by `assemble()` (the seal).
    pub tools_registry: &'a ScopedToolRegistry,
    /// Telemetry/audit sink.
    pub observer: &'a dyn Observer,
    /// Suppress stderr output (subagents/reviews run silent).
    pub silent: bool,
    /// Entry-declared interactivity for live-SOP step re-assembly (see
    /// [`ResolvedIo::live_sop_interactive`]).
    pub live_sop_interactive: bool,
    /// Approval policy + back-channel; `None` for paths that never prompt.
    pub approval: Option<&'a ApprovalManager>,
    /// The agent's filesystem policy, applied by the no-vision image-marker
    /// gate so a local marker counts as resolvable only when the agent's own
    /// file tools could read it. `None` on configless (test) paths, where the
    /// gate fails closed to a degrade. The gate lives in
    /// `crate::agent::turn::vision_route::resolve_vision_provider`.
    pub security: Option<&'a SecurityPolicy>,
    /// Vision-model routing config.
    pub multimodal_config: &'a MultimodalConfig,
    /// Full config, for resolving the configured `vision_model_provider`'s
    /// alias-specific runtime options (the `vision` override, endpoint URI,
    /// credentials) on the vision route. `None` on configless (test) paths,
    /// where the route falls back to the legacy factory.
    pub config: Option<&'a zeroclaw_config::schema::Config>,
    /// Agentic loop iteration cap.
    pub max_tool_iterations: usize,
    /// Lifecycle hooks; `None` when unconfigured.
    pub hooks: Option<&'a HookRunner>,
    /// Tools the policy denies (never invoked).
    pub excluded_tools: &'a [String],
    /// Tools exempt from call-dedup.
    pub dedup_exempt_tools: &'a [String],
    /// Activation set for on-demand (tool_search) MCP tools; shared so activated
    /// tools persist across iterations.
    pub activated_tools: Option<&'a Arc<Mutex<ActivatedToolSet>>>,
    /// Back-channel for the `model_switch` tool.
    pub model_switch_callback: Option<ModelSwitchCallback>,
    /// Loop-detection / ignore-tools / timing policy.
    pub pacing: &'a PacingConfig,
    /// Reject malformed tool-call protocol.
    pub strict_tool_parsing: bool,
    /// Allow concurrent tool execution.
    pub parallel_tools: bool,
    /// Truncation limit for tool outputs.
    pub max_tool_result_chars: usize,
    pub keep_tool_context_turns: usize,
    /// Capacity and proactive-trim budget resolved together for the selected
    /// route at the turn boundary.
    pub context_limits: ResolvedContextLimits,
    /// The turn engine's single authority for per-call `(provider, model)`
    /// limits. Daemon-backed agents pass a closure reading the shared live
    /// `Config`; configless (test) paths leave it `None` and the loop uses
    /// `context_limits`. Prevents recomputing capacity from a stale config
    /// snapshot when the active route or live config changes mid-turn.
    pub context_limits_resolver: Option<ContextLimitsResolver>,
    /// Tool-receipt tracer; `None` when receipts are off.
    pub receipt_generator: Option<&'a ReceiptGenerator>,
    /// Fine-grained loop behavior flags.
    pub knobs: &'a LoopKnobs,
}

/// The per-turn I/O wiring half of [`ResolvedAgentExecution::resolve`]'s input:
/// the borrowed sinks, channels, and policy handles a path holds for the turn.
/// A grouped input layer (not stored state); `resolve` spreads it into the bundle.
pub struct ResolvedIo<'a> {
    pub tools_registry: &'a ScopedToolRegistry,
    pub observer: &'a dyn Observer,
    pub silent: bool,
    /// Entry-declared interactivity carried so a live-SOP step's nested
    /// driver re-assembles MCP registries with the enclosing turn's posture
    /// (see `ScopedAssembly::interactive`). Set from the entry's declared
    /// interactive flag by the foreground `run` paths; every unattended
    /// surface (daemon, channel, streamed Agent turns, tests) sets false.
    /// Carried explicitly rather than derived from `silent`, which is about
    /// output, not about who owns the terminal.
    pub live_sop_interactive: bool,
    pub approval: Option<&'a ApprovalManager>,
    /// Filesystem policy for the no-vision image-marker gate; `None` on
    /// configless (test) paths. See [`ResolvedAgentExecution::security`].
    pub security: Option<&'a SecurityPolicy>,
    pub multimodal_config: &'a MultimodalConfig,
    /// Full config for vision-route provider-alias resolution; `None` on
    /// configless (test) paths. See [`ResolvedAgentExecution::config`].
    pub config: Option<&'a zeroclaw_config::schema::Config>,
    pub hooks: Option<&'a HookRunner>,
    pub activated_tools: Option<&'a Arc<Mutex<ActivatedToolSet>>>,
    pub model_switch_callback: Option<ModelSwitchCallback>,
    pub receipt_generator: Option<&'a ReceiptGenerator>,
}

/// The resolved per-agent runtime knobs half of [`ResolvedAgentExecution::resolve`]'s
/// input: the values derived from the agent's resolved config. A grouped input layer
/// (not stored state); `resolve` spreads it into the bundle.
pub struct ResolvedRuntimeKnobs<'a> {
    pub max_tool_iterations: usize,
    pub excluded_tools: &'a [String],
    pub dedup_exempt_tools: &'a [String],
    pub pacing: &'a PacingConfig,
    pub strict_tool_parsing: bool,
    pub parallel_tools: bool,
    pub max_tool_result_chars: usize,
    pub keep_tool_context_turns: usize,
    pub context_limits: ResolvedContextLimits,
    /// Single live limits authority; see [`ResolvedAgentExecution::context_limits_resolver`].
    pub context_limits_resolver: Option<ContextLimitsResolver>,
    pub knobs: &'a LoopKnobs,
}

impl<'a> ResolvedAgentExecution<'a> {
    pub fn resolve(
        model_access: ResolvedModelAccess<'a>,
        io: ResolvedIo<'a>,
        runtime: ResolvedRuntimeKnobs<'a>,
    ) -> Self {
        Self {
            model_access,
            tools_registry: io.tools_registry,
            observer: io.observer,
            silent: io.silent,
            live_sop_interactive: io.live_sop_interactive,
            approval: io.approval,
            security: io.security,
            multimodal_config: io.multimodal_config,
            config: io.config,
            max_tool_iterations: runtime.max_tool_iterations,
            hooks: io.hooks,
            excluded_tools: runtime.excluded_tools,
            dedup_exempt_tools: runtime.dedup_exempt_tools,
            activated_tools: io.activated_tools,
            model_switch_callback: io.model_switch_callback,
            pacing: runtime.pacing,
            strict_tool_parsing: runtime.strict_tool_parsing,
            parallel_tools: runtime.parallel_tools,
            max_tool_result_chars: runtime.max_tool_result_chars,
            keep_tool_context_turns: runtime.keep_tool_context_turns,
            context_limits: runtime.context_limits,
            context_limits_resolver: runtime.context_limits_resolver,
            receipt_generator: io.receipt_generator,
            knobs: runtime.knobs,
        }
    }
}

#[cfg(test)]
mod run_model_query_tests {
    use super::ResolvedModelAccess;
    use crate::agent::cost::{TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext};
    use async_trait::async_trait;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
    use zeroclaw_api::model_provider::{
        ChatRequest, ChatResponse, SemanticEmptyTerminalCompletion, ToolCall,
    };
    use zeroclaw_providers::reliable::ReliableModelProvider;
    use zeroclaw_providers::traits::TokenUsage;
    use zeroclaw_providers::{ChatMessage, ModelProvider, ReliableRejectedCompletionUsage};

    /// Provider stub returning a fixed reply WITH token usage, so the seam's
    /// cost-recording path has something to record.
    struct UsageProvider;

    #[async_trait]
    impl ModelProvider for UsageProvider {
        // Required by the trait but unused: `run_model_query` dispatches through
        // `chat`, which is overridden below to carry token usage.
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("ok".to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Ok(ChatResponse {
                text: Some("ok".to_string()),
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    input_tokens: Some(100),
                    output_tokens: Some(20),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
            })
        }
    }

    impl Attributable for UsageProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            "usage-provider"
        }
    }

    struct SemanticEmptyThenTextProvider {
        calls: Arc<AtomicUsize>,
        persist_empty: bool,
    }

    #[async_trait]
    impl ModelProvider for SemanticEmptyThenTextProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            let rejected = self.persist_empty || attempt == 0;
            Ok(ChatResponse {
                text: (!rejected).then(|| "recovered".to_string()),
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    input_tokens: Some(80),
                    output_tokens: Some(if rejected { 5 } else { 7 }),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
            })
        }
    }

    impl Attributable for SemanticEmptyThenTextProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "semantic-empty-test"
        }
    }

    /// Answers empty once (billed, then retried by Reliable), and never
    /// answers the retry.
    struct EmptyThenHangProvider {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModelProvider for EmptyThenHangProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            if self.calls.fetch_add(1, Ordering::SeqCst) > 0 {
                std::future::pending::<()>().await;
            }
            Ok(ChatResponse {
                text: None,
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    input_tokens: Some(80),
                    output_tokens: Some(5),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..TokenUsage::default()
                }),
                reasoning_content: None,
            })
        }
    }

    impl Attributable for EmptyThenHangProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "empty-then-hang-test"
        }
    }

    struct DirectResponseProvider {
        response: ChatResponse,
    }

    #[async_trait]
    impl ModelProvider for DirectResponseProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Ok(self.response.clone())
        }
    }

    impl Attributable for DirectResponseProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "direct-response-test"
        }
    }

    fn access(provider: &UsageProvider) -> ResolvedModelAccess<'_> {
        ResolvedModelAccess {
            model_provider: provider,
            provider_name: "custom",
            model: "test-model",
            dispatch_model: "test-model",
            temperature: None,
        }
    }

    fn direct_access(provider: &DirectResponseProvider) -> ResolvedModelAccess<'_> {
        ResolvedModelAccess {
            model_provider: provider,
            provider_name: "custom",
            model: "test-model",
            dispatch_model: "test-model",
            temperature: None,
        }
    }

    #[tokio::test]
    async fn run_model_query_preserves_native_thinking_while_sanitizing_messages() {
        use zeroclaw_api::model_provider::{NativeThinkingParams, ThinkingLevel};
        struct NativeQueryProbe;
        impl Attributable for NativeQueryProbe {
            fn role(&self) -> Role {
                Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
            }
            fn alias(&self) -> &str {
                "native-query-probe"
            }
        }
        #[async_trait]
        impl ModelProvider for NativeQueryProbe {
            async fn chat_with_system(
                &self,
                _system: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("query must use ChatRequest")
            }
            async fn chat(
                &self,
                request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                assert_eq!(request.thinking_level, Some(ThinkingLevel::Low));
                assert_eq!(
                    request.thinking.map(|thinking| thinking.budget_tokens),
                    Some(2_048)
                );
                assert!(!request.messages[0].content.contains("[IMAGE:"));
                Ok(ChatResponse {
                    text: Some("native query complete".into()),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                })
            }
        }
        let messages = [ChatMessage::user(
            "inspect [IMAGE:https://example.test/frame.png]",
        )];
        let result = ResolvedModelAccess {
            model_provider: &NativeQueryProbe,
            provider_name: "custom",
            model: "test-model",
            dispatch_model: "test-model",
            temperature: None,
        }
        .run_model_query(
            ChatRequest {
                messages: &messages,
                tools: None,
                thinking: Some(NativeThinkingParams {
                    budget_tokens: 2_048,
                    display: None,
                }),
                thinking_level: Some(ThinkingLevel::Low),
            },
            &mut Vec::new(),
        )
        .await
        .unwrap();
        assert_eq!(result.text.as_deref(), Some("native query complete"));
    }

    // Unscoped: no cost-tracking context on the task. Budget-gate allows (no-op),
    // usage recording is skipped, and the call still returns the provider's
    // response. This is the tests / CLI-without-cost shape.
    #[tokio::test]
    async fn run_model_query_returns_response_and_no_op_meters_when_unscoped() {
        let provider = UsageProvider;
        let messages = [ChatMessage::user("hi")];
        let resp = access(&provider)
            .run_model_query(
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                &mut Vec::new(),
            )
            .await
            .expect("query ok");
        assert_eq!(resp.text.as_deref(), Some("ok"));
    }

    // Scoped: an accumulation-only cost context is present, so the seam records
    // the returned token usage into the turn accumulator (proving budget-gate ->
    // dispatch -> record are wired, not just the dispatch).
    #[tokio::test]
    async fn run_model_query_records_usage_under_cost_scope() {
        let provider = UsageProvider;
        let messages = [ChatMessage::user("hi")];
        let ctx = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = Arc::clone(&ctx.turn_usage);

        let resp = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                access(&provider)
                    .run_model_query(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        &mut Vec::new(),
                    )
                    .await
            })
            .await
            .expect("query ok");

        assert_eq!(resp.text.as_deref(), Some("ok"));
        let recorded = *turn_usage.lock();
        assert_eq!(recorded.input_tokens, 100);
        assert_eq!(recorded.output_tokens, 20);
    }

    #[tokio::test]
    async fn run_model_query_separates_rejected_reliable_usage_from_context_fill() {
        let calls = Arc::new(AtomicUsize::new(0));
        let reliable = ReliableModelProvider::new(
            "reliable",
            vec![(
                "primary".to_string(),
                Box::new(SemanticEmptyThenTextProvider {
                    calls: Arc::clone(&calls),
                    persist_empty: false,
                }) as Box<dyn ModelProvider>,
            )],
            1,
            1,
        );
        let messages = [ChatMessage::user("hi")];
        let ctx = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = Arc::clone(&ctx.turn_usage);

        let mut summaries = Vec::new();
        let response = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                ResolvedModelAccess {
                    model_provider: &reliable,
                    provider_name: "reliable",
                    model: "test-model",
                    dispatch_model: "test-model",
                    temperature: None,
                }
                .run_model_query(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    &mut summaries,
                )
                .await
            })
            .await
            .expect("the second Reliable attempt succeeds");

        assert_eq!(
            response.usage.expect("accepted usage").output_tokens,
            Some(7)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let recorded = *turn_usage.lock();
        assert_eq!(recorded.input_tokens, 160);
        assert_eq!(recorded.output_tokens, 12);
        assert_eq!(recorded.last_input_tokens, 80);
        // The summary projects exactly what the gateway ledger needs: the
        // rejected first attempt plus the accepted second attempt.
        assert_eq!(summaries.len(), 2);
        assert!(!summaries[0].accepted);
        assert_eq!(summaries[0].input_tokens, Some(80));
        assert_eq!(summaries[0].output_tokens, Some(5));
        assert!(summaries[1].accepted);
        assert_eq!(summaries[1].input_tokens, Some(80));
        assert_eq!(summaries[1].output_tokens, Some(7));
    }

    #[tokio::test]
    async fn semantic_empty_fallback_settles_all_attempts_as_rejected() {
        use std::collections::HashMap;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};
        use zeroclaw_providers::anthropic::AnthropicModelProvider;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "model-b",
                "content": [],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 50, "output_tokens": 5, "iterations": [
                    {"type": "message", "model": "model-a", "input_tokens": 100, "output_tokens": 10},
                    {"type": "fallback_message", "model": "model-b", "input_tokens": 50, "output_tokens": 5}
                ]}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let provider = AnthropicModelProvider::builder("test")
            .credential(Some("test-key"))
            .base_url(&server.uri())
            .server_fallback_models(vec!["model-b".into()])
            .build();
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            crate::cost::CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let ctx = ToolLoopCostTrackingContext::new(
            tracker,
            Arc::new(HashMap::from([(
                "anthropic.test".to_string(),
                HashMap::from([
                    ("model-a.input".to_string(), 1.0),
                    ("model-a.output".to_string(), 2.0),
                    ("model-b.input".to_string(), 3.0),
                    ("model-b.output".to_string(), 4.0),
                ]),
            )])),
        );
        let messages = [ChatMessage::user("hello")];
        let mut summaries = Vec::new();
        let result = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "anthropic.test",
                    model: "model-a",
                    dispatch_model: "model-a",
                    temperature: None,
                }
                .run_model_query(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    &mut summaries,
                )
                .await
            })
            .await;
        assert!(result.is_err());
        assert_eq!(summaries.len(), 2);
        assert!(summaries.iter().all(|summary| !summary.accepted));
        assert_eq!(summaries[0].model, "model-a");
        assert_eq!(summaries[1].model, "model-b");
        assert!((summaries[0].cost_usd.unwrap() - 120.0 / 1_000_000.0).abs() < 1e-12);
        assert!((summaries[1].cost_usd.unwrap() - 170.0 / 1_000_000.0).abs() < 1e-12);
        let stored = std::fs::read_to_string(workspace.path().join("state/costs.jsonl")).unwrap();
        let rows: Vec<zeroclaw_config::cost::types::CostRecord> = stored
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].usage.model, "model-a");
        assert_eq!(rows[1].usage.model, "model-b");
        assert_eq!(rows[0].usage.total_tokens, 110);
        assert_eq!(rows[1].usage.total_tokens, 55);
    }

    #[tokio::test]
    async fn incomplete_fallback_invalid_prior_is_not_billed_in_ordinary_turns() {
        use std::collections::HashMap;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};
        use zeroclaw_providers::anthropic::AnthropicModelProvider;

        let mut results = Vec::new();
        for partial in [false, true] {
            let server = MockServer::start().await;
            let prior = if partial {
                serde_json::json!({"type": "message", "model": "model-a", "input_tokens": 7})
            } else {
                serde_json::json!({"type": "message", "model": "model-a"})
            };
            Mock::given(method("POST"))
                .and(path("/v1/messages"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "model": "model-b",
                    "content": [{"type": "fallback"}, {"type": "text", "text": "partial"}],
                    "stop_reason": "max_tokens",
                    "usage": {"input_tokens": 50, "output_tokens": 5, "iterations": [
                        prior,
                        {"type": "fallback_message", "model": "model-b", "input_tokens": 50, "output_tokens": 5}
                    ]}
                })))
                .expect(1)
                .mount(&server)
                .await;
            let provider = AnthropicModelProvider::builder("test")
                .credential(Some("test-key"))
                .base_url(&server.uri())
                .server_fallback_models(vec!["model-b".into()])
                .build();
            let workspace = tempfile::TempDir::new().unwrap();
            let tracker = Arc::new(
                crate::cost::CostTracker::new(
                    zeroclaw_config::schema::CostConfig::default(),
                    workspace.path(),
                )
                .unwrap(),
            );
            let ctx = ToolLoopCostTrackingContext::new(
                tracker,
                Arc::new(HashMap::from([(
                    "anthropic.test".to_string(),
                    HashMap::from([
                        ("model-a.input".to_string(), 1.0),
                        ("model-a.output".to_string(), 2.0),
                        ("model-b.input".to_string(), 3.0),
                        ("model-b.output".to_string(), 4.0),
                    ]),
                )])),
            );
            let turn_usage = Arc::clone(&ctx.turn_usage);
            let messages = [ChatMessage::user("hello")];
            let mut summaries = Vec::new();
            let result = TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(Some(ctx), async {
                    ResolvedModelAccess {
                        model_provider: &provider,
                        provider_name: "anthropic.test",
                        model: "model-a",
                        dispatch_model: "model-a",
                        temperature: None,
                    }
                    .run_model_query(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking: None,
                            thinking_level: None,
                        },
                        &mut summaries,
                    )
                    .await
                })
                .await;
            assert!(result.is_err());
            assert_eq!(summaries.len(), 1);
            assert_eq!(summaries[0].model, "model-b");
            let usage = *turn_usage.lock();
            let stored =
                std::fs::read_to_string(workspace.path().join("state/costs.jsonl")).unwrap();
            let rows: Vec<zeroclaw_config::cost::types::CostRecord> = stored
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].usage.model, "model-b");
            assert_eq!(rows[0].usage.total_tokens, 55);
            results.push((
                usage.input_tokens,
                usage.output_tokens,
                usage.cost_usd,
                rows.iter()
                    .map(|row| {
                        (
                            row.usage.model.clone(),
                            row.usage.total_tokens,
                            row.usage.cost_usd,
                        )
                    })
                    .collect::<Vec<_>>(),
            ));
        }
        assert_eq!(results[0], results[1]);
    }

    #[tokio::test]
    async fn run_model_query_prices_anthropic_fallback_attempts_by_attribution() {
        if super::super::run_anthropic_test_in_fresh_process(
            "agent::turn::execution::run_model_query_tests::run_model_query_prices_anthropic_fallback_attempts_by_attribution",
            "ZEROCLAW_ANTHROPIC_FALLBACK_QUERY_TEST_CHILD",
        ) {
            return;
        }

        use std::collections::HashMap;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};
        use zeroclaw_providers::anthropic::AnthropicModelProvider;

        for (attributed, overflow) in [(true, false), (false, false), (true, true)] {
            let server = MockServer::start().await;
            let (prior_input, prior_output, input, read, output) = if overflow {
                (7, 0, u64::MAX - 1, 1, 0)
            } else {
                (100, 10, 50, 0, 5)
            };
            let mut usage = serde_json::json!({"input_tokens": input, "output_tokens": output});
            if overflow {
                usage["cache_read_input_tokens"] = serde_json::json!(read);
            }
            let mut terminal = serde_json::json!({"type": "fallback_message"});
            if attributed {
                terminal["model"] = serde_json::json!("model-b");
                terminal
                    .as_object_mut()
                    .unwrap()
                    .extend(usage.as_object().unwrap().clone());
            }
            usage["iterations"] = serde_json::json!([
                {"type": "message", "model": "model-a", "input_tokens": prior_input, "output_tokens": prior_output},
                terminal
            ]);
            let mut content = Vec::new();
            if overflow {
                // Zero output needs an aligned, explicitly billable handoff.
                content.push(serde_json::json!({
                    "type": "fallback",
                    "from": {"model": "model-a"}, "to": {"model": "model-b"},
                    "trigger": {"type": "refusal", "category": "reasoning_extraction"}
                }));
            }
            content.push(serde_json::json!({"type": "text", "text": "done"}));
            let mut body = serde_json::json!({
                "content": content,
                "stop_reason": "end_turn",
                "usage": usage
            });
            if attributed {
                body["model"] = serde_json::json!("model-b");
            }
            Mock::given(method("POST"))
                .and(path("/v1/messages"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
            let provider = AnthropicModelProvider::builder("test")
                .credential(Some("test-key"))
                .base_url(&server.uri())
                .server_fallback_models(vec!["model-b".to_string()])
                .build();
            let workspace = tempfile::TempDir::new().unwrap();
            let tracker = Arc::new(
                crate::cost::CostTracker::new(
                    zeroclaw_config::schema::CostConfig::default(),
                    workspace.path(),
                )
                .unwrap(),
            );
            let ctx = ToolLoopCostTrackingContext::new(
                tracker,
                Arc::new(HashMap::from([(
                    "anthropic.test".to_string(),
                    HashMap::from([
                        ("model-a.input".to_string(), 1.0),
                        ("model-a.output".to_string(), 2.0),
                        ("model-b.input".to_string(), 3.0),
                        ("model-b.output".to_string(), 4.0),
                        ("model-b.cached_input".to_string(), 0.5),
                        ("(unattributed).input".to_string(), 99.0),
                        ("(unattributed).output".to_string(), 99.0),
                    ]),
                )])),
            );
            let turn_usage = Arc::clone(&ctx.turn_usage);
            let messages = [ChatMessage::user("hello")];
            let mut summaries = Vec::new();
            TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(Some(ctx), async {
                    ResolvedModelAccess {
                        model_provider: &provider,
                        provider_name: "anthropic.test",
                        model: "model-a",
                        dispatch_model: "model-a",
                        temperature: None,
                    }
                    .run_model_query(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        &mut summaries,
                    )
                    .await
                })
                .await
                .expect("fallback response");
            assert_eq!(summaries.len(), 2);
            assert_eq!(summaries[0].model, "model-a");
            assert!(!summaries[0].accepted);
            let prior_cost = if overflow { 7.0 } else { 120.0 } / 1_000_000.0;
            assert!((summaries[0].cost_usd.unwrap() - prior_cost).abs() < 1e-12);
            assert_eq!(
                summaries[1].model,
                if attributed {
                    "model-b"
                } else {
                    "(unattributed)"
                }
            );
            assert!(summaries[1].accepted);
            let (tx, mut rx) = tokio::sync::mpsc::channel(summaries.len());
            super::super::max_iter::emit_summary_attempt_usage(Some(&tx), &summaries).await;
            for summary in &summaries {
                let expected_route = (summary.accepted && !attributed).then_some("model-a");
                assert_eq!(summary.accepted_route_model.as_deref(), expected_route);
                let zeroclaw_api::agent::TurnEvent::Usage {
                    provider_ref,
                    accepted_route_model,
                    ..
                } = rx.try_recv().unwrap()
                else {
                    panic!("expected summary usage");
                };
                assert_eq!(provider_ref, "anthropic.test");
                assert_eq!(accepted_route_model.as_deref(), expected_route);
            }
            let expected = if overflow {
                (input as f64 * 3.0 + 0.5) / 1_000_000.0
            } else if attributed {
                170.0 / 1_000_000.0
            } else {
                0.0
            };
            assert!((summaries[1].cost_usd.unwrap() - expected).abs() < 1e-12);
            let usage = *turn_usage.lock();
            assert_eq!(
                (
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.last_input_tokens
                ),
                if overflow {
                    (u64::MAX, 0, u64::MAX)
                } else {
                    (150, 15, 50)
                }
            );
            assert!((usage.cost_usd - (prior_cost + expected)).abs() < 1e-12);
            let ledger =
                std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
                    .expect("persisted cost ledger");
            let rows: Vec<zeroclaw_config::cost::types::CostRecord> = ledger
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].usage.model, "model-a");
            assert_eq!(rows[0].usage.total_tokens, prior_input + prior_output);
            assert_eq!(
                rows[1].usage.model,
                if attributed {
                    "model-b"
                } else {
                    "(unattributed)"
                }
            );
            assert_eq!(rows[1].usage.total_tokens, input + read + output);
            assert_eq!(rows[1].usage.cached_input_tokens, read);
            assert_eq!(rows[0].usage.cost_usd, summaries[0].cost_usd.unwrap());
            assert_eq!(rows[1].usage.cost_usd, summaries[1].cost_usd.unwrap());
            assert_eq!(rows[1].usage.pricing_available, attributed);
            assert_eq!(
                rows[1].usage.unpriced_tokens,
                if attributed { 0 } else { 55 }
            );
        }
    }

    async fn check_fallback_refusal_chargeability(
        trigger: Option<serde_json::Value>,
        expected_cost: Option<f64>,
        expected_unpriced: u64,
        stop_reason: &str,
        budget_check: bool,
        prior_output: u64,
    ) {
        use std::collections::HashMap;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};
        use zeroclaw_providers::anthropic::AnthropicModelProvider;

        let server = MockServer::start().await;
        let mut fallback = serde_json::json!({
            "type": "fallback",
            "from": {"model": "model-a"},
            "to": {"model": "model-b"}
        });
        if let Some(trigger) = trigger {
            fallback["trigger"] = trigger;
        }
        Mock::given(method("POST"))
                .and(path("/v1/messages"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "model": "model-b",
                    "content": [fallback, {"type": "text", "text": "done"}],
                    "stop_reason": stop_reason,
                    "usage": {"input_tokens": 412, "output_tokens": 264, "iterations": [
                        {"type": "message", "model": "model-a", "input_tokens": 535, "output_tokens": prior_output},
                        {"type": "fallback_message", "model": "model-b", "input_tokens": 412, "output_tokens": 264}
                    ]}
                })))
                .expect(1)
                .mount(&server)
                .await;
        let provider = AnthropicModelProvider::builder("test")
            .credential(Some("test-key"))
            .base_url(&server.uri())
            .server_fallback_models(vec!["model-b".into()])
            .build();
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            crate::cost::CostTracker::new(
                zeroclaw_config::schema::CostConfig {
                    daily_limit_usd: if budget_check { 0.5 } else { 10.0 },
                    ..Default::default()
                },
                workspace.path(),
            )
            .unwrap(),
        );
        let ctx = ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(HashMap::from([(
                "anthropic.test".to_string(),
                HashMap::from([
                    (
                        "model-a.input".to_string(),
                        if budget_check { 1000.0 } else { 1.0 },
                    ),
                    ("model-a.output".to_string(), 2.0),
                    ("model-b.input".to_string(), 3.0),
                    ("model-b.output".to_string(), 4.0),
                ]),
            )])),
        );
        let turn_usage = Arc::clone(&ctx.turn_usage);
        let messages = [ChatMessage::user("hello")];
        let mut summaries = Vec::new();
        let result = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "anthropic.test",
                    model: "model-a",
                    dispatch_model: "model-a",
                    temperature: None,
                }
                .run_model_query(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    &mut summaries,
                )
                .await
            })
            .await;
        if stop_reason == "max_tokens" {
            let error = result.expect_err("an incomplete response remains an error");
            let incomplete = error
                .downcast_ref::<zeroclaw_api::model_provider::AnthropicIncompleteError>()
                .expect("typed incomplete response");
            assert_eq!(
                incomplete.reason,
                zeroclaw_api::model_provider::AnthropicIncompleteReason::OutputLimit
            );
            assert!(!incomplete.recovery_eligible);
        } else {
            result.expect("fallback response");
        }
        let ledger = std::fs::read_to_string(workspace.path().join("state/costs.jsonl"))
            .expect("persisted cost ledger");
        let rows: Vec<zeroclaw_config::cost::types::CostRecord> = ledger
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].usage.total_tokens, 535 + prior_output);
        let serialized = serde_json::to_value(&rows[0]).unwrap();
        assert!(serialized.get("chargeability").is_none());
        assert!(serialized["usage"].get("chargeability").is_none());
        assert_eq!(rows[0].usage.unpriced_tokens, expected_unpriced);
        assert_eq!(rows[0].usage.pricing_available, expected_cost.is_some());
        let total = *turn_usage.lock();
        assert_eq!(total.input_tokens, 947);
        assert_eq!(total.output_tokens, 264 + prior_output);
        assert_eq!(total.unpriced_tokens, expected_unpriced);
        match (total.complete_cost(), expected_cost) {
            (Some(actual), Some(prior)) => assert!((actual - prior - 0.002292).abs() < 1e-12),
            (None, None) => {}
            pair => panic!("unexpected total cost: {pair:?}"),
        }
        match (summaries[0].cost_usd, expected_cost) {
            (Some(actual), Some(expected)) => assert!((actual - expected).abs() < 1e-12),
            (None, None) => {}
            pair => panic!("unexpected attempt cost: {pair:?}"),
        }
        if let Some(expected) = expected_cost {
            assert!((rows[0].usage.cost_usd - expected).abs() < 1e-12);
        }
        assert!((rows[1].usage.cost_usd - 0.002292).abs() < 1e-12);
        if budget_check {
            let exceeded = matches!(
                tracker.check_budget(0.0).unwrap(),
                zeroclaw_config::cost::types::BudgetCheck::Exceeded { .. }
            );
            assert_eq!(exceeded, expected_cost == Some(0.535));
        }
    }

    #[tokio::test]
    async fn anthropic_fallback_chargeability_unbilled() {
        check_fallback_refusal_chargeability(
            Some(serde_json::json!({"type": "refusal", "category": "cyber"})),
            Some(0.0),
            0,
            "end_turn",
            false,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn anthropic_terminal_refusal_chargeability_reaches_ledger() {
        use std::collections::HashMap;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};
        use zeroclaw_providers::anthropic::AnthropicModelProvider;

        for (category, expected, unpriced) in [
            (serde_json::json!("cyber"), 0.0, 0),
            (serde_json::json!("bio"), 0.001236, 0),
            (serde_json::json!("unrecognized"), 0.0, 412),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/messages"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "model": "model-b", "stop_reason": "refusal", "stop_details": {"category": category},
                    "content": [{"type": "fallback", "from": {"model": "model-a"}, "to": {"model": "model-b"}, "trigger": {"type": "refusal", "category": "cyber"}}],
                    "usage": {"input_tokens": 412, "output_tokens": 0, "iterations": [
                        {"type": "message", "model": "model-a", "input_tokens": 535, "output_tokens": 0},
                        {"type": "fallback_message", "model": "model-b", "input_tokens": 412, "output_tokens": 0}
                    ]}
                })))
                .expect(1)
                .mount(&server)
                .await;
            let provider = AnthropicModelProvider::builder("test")
                .credential(Some("test-key"))
                .base_url(&server.uri())
                .server_fallback_models(vec!["model-b".into()])
                .build();
            let workspace = tempfile::TempDir::new().unwrap();
            let tracker = Arc::new(
                crate::cost::CostTracker::new(Default::default(), workspace.path()).unwrap(),
            );
            let ctx = ToolLoopCostTrackingContext::new(
                tracker,
                Arc::new(HashMap::from([(
                    "anthropic.test".to_string(),
                    HashMap::from([
                        ("model-a.input".to_string(), 1.0),
                        ("model-a.output".to_string(), 2.0),
                        ("model-b.input".to_string(), 3.0),
                        ("model-b.output".to_string(), 4.0),
                    ]),
                )])),
            );
            let messages = [ChatMessage::user("hello")];
            let mut summaries = Vec::new();
            let result = TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(Some(ctx), async {
                    ResolvedModelAccess {
                        model_provider: &provider,
                        provider_name: "anthropic.test",
                        model: "model-a",
                        dispatch_model: "model-a",
                        temperature: None,
                    }
                    .run_model_query(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking: None,
                            thinking_level: None,
                        },
                        &mut summaries,
                    )
                    .await
                })
                .await;
            assert!(result.is_err(), "refusal must remain an error");
            let ledger =
                std::fs::read_to_string(workspace.path().join("state/costs.jsonl")).unwrap();
            let rows: Vec<zeroclaw_config::cost::types::CostRecord> = ledger
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[1].usage.model, "model-b");
            assert!((rows[1].usage.cost_usd - expected).abs() < 1e-12);
            assert_eq!(rows[1].usage.unpriced_tokens, unpriced);
            assert_eq!(rows[1].usage.pricing_available, unpriced == 0);
        }
    }

    #[tokio::test]
    async fn anthropic_fallback_cache_bands_reach_ledger_for_billed_and_unbilled() {
        use std::collections::HashMap;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};
        use zeroclaw_providers::anthropic::AnthropicModelProvider;

        for (category, expected) in [("cyber", 0.0), ("bio", 0.000310)] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/messages"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "model": "model-b", "stop_reason": "end_turn",
                    "content": [{"type": "fallback", "from": {"model": "model-a"}, "to": {"model": "model-b"}, "trigger": {"type": "refusal", "category": category}}, {"type": "text", "text": "done"}],
                    "usage": {"input_tokens": 20, "output_tokens": 2, "iterations": [
                        {"type": "message", "model": "model-a", "input_tokens": 100, "output_tokens": 0, "cache_read_input_tokens": 20, "cache_creation_input_tokens": 30},
                        {"type": "fallback_message", "model": "model-b", "input_tokens": 20, "output_tokens": 2}
                    ]}
                })))
                .expect(1)
                .mount(&server)
                .await;
            let provider = AnthropicModelProvider::builder("test")
                .credential(Some("test-key"))
                .base_url(&server.uri())
                .server_fallback_models(vec!["model-b".into()])
                .build();
            let workspace = tempfile::TempDir::new().unwrap();
            let tracker = Arc::new(
                crate::cost::CostTracker::new(Default::default(), workspace.path()).unwrap(),
            );
            let ctx = ToolLoopCostTrackingContext::new(
                tracker,
                Arc::new(HashMap::from([(
                    "anthropic.test".to_string(),
                    HashMap::from([
                        ("model-a.input".to_string(), 2.0),
                        ("model-a.cached_input".to_string(), 1.0),
                        ("model-a.cache_write".to_string(), 3.0),
                        ("model-a.output".to_string(), 4.0),
                        ("model-b.input".to_string(), 3.0),
                        ("model-b.output".to_string(), 4.0),
                    ]),
                )])),
            );
            let messages = [ChatMessage::user("hello")];
            let mut summaries = Vec::new();
            let result = TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(Some(ctx), async {
                    ResolvedModelAccess {
                        model_provider: &provider,
                        provider_name: "anthropic.test",
                        model: "model-a",
                        dispatch_model: "model-a",
                        temperature: None,
                    }
                    .run_model_query(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking: None,
                            thinking_level: None,
                        },
                        &mut summaries,
                    )
                    .await
                })
                .await;
            result.expect("fallback succeeds");
            let ledger =
                std::fs::read_to_string(workspace.path().join("state/costs.jsonl")).unwrap();
            let rows: Vec<zeroclaw_config::cost::types::CostRecord> = ledger
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].usage.model, "model-a");
            assert_eq!(
                (
                    rows[0].usage.cached_input_tokens,
                    rows[0].usage.cache_creation_input_tokens
                ),
                (20, 30)
            );
            assert!((rows[0].usage.cost_usd - expected).abs() < 1e-12);
            assert_eq!(rows[0].usage.unpriced_tokens, 0);
        }
    }

    #[tokio::test]
    async fn dropped_fallback_handoff_settles_each_attempt_once() {
        use std::collections::HashMap;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};
        use zeroclaw_providers::anthropic::AnthropicModelProvider;
        use zeroclaw_providers::dispatch::{AccountedChatScope, ProviderDispatch};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "model-b", "stop_reason": "max_tokens",
                "content": [{"type": "fallback", "from": {"model": "model-a"}, "to": {"model": "model-b"}, "trigger": {"type": "refusal", "category": "cyber"}}, {"type": "text", "text": "partial"}],
                "usage": {"input_tokens": 412, "output_tokens": 264, "iterations": [
                    {"type": "message", "model": "model-a", "input_tokens": 535, "output_tokens": 0},
                    {"type": "fallback_message", "model": "model-b", "input_tokens": 412, "output_tokens": 264}
                ]}
            })))
            .expect(1)
            .mount(&server).await;
        let provider = AnthropicModelProvider::builder("test")
            .credential(Some("test-key"))
            .base_url(&server.uri())
            .server_fallback_models(vec!["model-b".into()])
            .build();
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker =
            Arc::new(crate::cost::CostTracker::new(Default::default(), workspace.path()).unwrap());
        let ctx = ToolLoopCostTrackingContext::new(
            tracker,
            Arc::new(HashMap::from([(
                "anthropic.test".to_string(),
                HashMap::from([
                    ("model-a.input".to_string(), 1.0),
                    ("model-a.output".to_string(), 2.0),
                    ("model-b.input".to_string(), 3.0),
                    ("model-b.output".to_string(), 4.0),
                ]),
            )])),
        );
        let messages = [ChatMessage::user("hello")];
        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                let scope = AccountedChatScope::new();
                let handoff = super::ProviderCallHandoff::new(&scope);
                let result = scope
                    .scope(super::with_exact_dispatch_route(
                        "anthropic.test".to_string(),
                        "model-a".to_string(),
                        ProviderDispatch::from_ref(&provider).chat(
                            ChatRequest {
                                messages: &messages,
                                tools: None,
                                thinking: None,
                                thinking_level: None,
                            },
                            "model-a",
                            None,
                        ),
                    ))
                    .await;
                assert!(result.is_err());
                drop(handoff);
                assert!(scope.take().attempts().is_empty());
            })
            .await;
        let ledger = std::fs::read_to_string(workspace.path().join("state/costs.jsonl")).unwrap();
        let rows: Vec<zeroclaw_config::cost::types::CostRecord> = ledger
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (
                &*rows[0].usage.model,
                rows[0].usage.cost_usd,
                rows[0].usage.unpriced_tokens
            ),
            ("model-a", 0.0, 0)
        );
        assert_eq!(&rows[1].usage.model, "model-b");
        assert!((rows[1].usage.cost_usd - 0.002292).abs() < 1e-12);
    }

    #[tokio::test]
    async fn anthropic_fallback_chargeability_unbilled_incomplete() {
        check_fallback_refusal_chargeability(
            Some(serde_json::json!({"type": "refusal", "category": "cyber"})),
            Some(0.0),
            0,
            "max_tokens",
            false,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn anthropic_fallback_chargeability_billed() {
        check_fallback_refusal_chargeability(
            Some(serde_json::json!({"type": "refusal", "category": "bio"})),
            Some(0.000535),
            0,
            "end_turn",
            false,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn anthropic_fallback_chargeability_unknown() {
        check_fallback_refusal_chargeability(None, None, 535, "end_turn", false, 0).await;
    }

    #[tokio::test]
    async fn anthropic_fallback_chargeability_unbilled_preserves_budget() {
        check_fallback_refusal_chargeability(
            Some(serde_json::json!({"type": "refusal", "category": "cyber"})),
            Some(0.0),
            0,
            "end_turn",
            true,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn anthropic_fallback_chargeability_billed_spends_budget() {
        check_fallback_refusal_chargeability(
            Some(serde_json::json!({"type": "refusal", "category": "bio"})),
            Some(0.535),
            0,
            "end_turn",
            true,
            0,
        )
        .await;
    }

    #[tokio::test]
    async fn anthropic_fallback_chargeability_category_matrix() {
        for (category, cost) in [
            (serde_json::json!("frontier_llm"), 0.000535),
            (serde_json::json!("reasoning_extraction"), 0.000535),
            (serde_json::json!("general_harms"), 0.0),
            (serde_json::json!("cryptanalysis"), 0.0),
            (serde_json::Value::Null, 0.0),
        ] {
            check_fallback_refusal_chargeability(
                Some(serde_json::json!({"type": "refusal", "category": category})),
                Some(cost),
                0,
                "end_turn",
                false,
                0,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn anthropic_fallback_chargeability_output_is_billed() {
        check_fallback_refusal_chargeability(
            Some(serde_json::json!({"type": "refusal", "category": "cyber"})),
            Some(0.000555),
            0,
            "end_turn",
            false,
            10,
        )
        .await;
    }

    #[tokio::test]
    async fn a_dropped_run_model_query_still_bills_its_finished_attempts() {
        let calls = Arc::new(AtomicUsize::new(0));
        let reliable = ReliableModelProvider::new(
            "reliable",
            vec![(
                "primary".to_string(),
                Box::new(EmptyThenHangProvider {
                    calls: Arc::clone(&calls),
                }) as Box<dyn ModelProvider>,
            )],
            1,
            1,
        );
        let messages = [ChatMessage::user("hi")];
        let ctx = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = Arc::clone(&ctx.turn_usage);

        let mut summaries = Vec::new();
        // The timeout sits outside the cost scope, as a caller's own timeout does.
        let outcome = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(ctx), async {
                ResolvedModelAccess {
                    model_provider: &reliable,
                    provider_name: "reliable",
                    model: "test-model",
                    dispatch_model: "test-model",
                    temperature: None,
                }
                .run_model_query(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    &mut summaries,
                )
                .await
            }),
        )
        .await;

        assert!(
            outcome.is_err(),
            "the retry never answers, so the call times out"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let recorded = *turn_usage.lock();
        assert_eq!(recorded.input_tokens, 80);
        assert_eq!(recorded.output_tokens, 5);
        assert_eq!(recorded.last_input_tokens, 0);
    }

    #[tokio::test]
    async fn run_model_query_records_rejected_reliable_usage_on_exhaustion() {
        let reliable = ReliableModelProvider::new(
            "reliable",
            vec![(
                "primary".to_string(),
                Box::new(SemanticEmptyThenTextProvider {
                    calls: Arc::new(AtomicUsize::new(0)),
                    persist_empty: true,
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let messages = [ChatMessage::user("hi")];
        let ctx = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = Arc::clone(&ctx.turn_usage);

        let mut summaries = Vec::new();
        let error = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                ResolvedModelAccess {
                    model_provider: &reliable,
                    provider_name: "reliable",
                    model: "test-model",
                    dispatch_model: "test-model",
                    temperature: None,
                }
                .run_model_query(
                    ChatRequest {
                        messages: &messages,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    &mut summaries,
                )
                .await
                .expect_err("semantic-empty exhaustion must fail")
            })
            .await;

        assert!(
            error
                .chain()
                .any(|cause| cause.is::<ReliableRejectedCompletionUsage>())
        );
        let recorded = *turn_usage.lock();
        assert_eq!(recorded.input_tokens, 80);
        assert_eq!(recorded.output_tokens, 5);
        assert_eq!(recorded.last_input_tokens, 0);
        // Exhaustion still yields a projectable rejected summary so terminal
        // exits keep the ledger complete.
        assert_eq!(summaries.len(), 1);
        assert!(!summaries[0].accepted);
        assert_eq!(summaries[0].input_tokens, Some(80));
        assert_eq!(summaries[0].output_tokens, Some(5));
    }

    #[tokio::test]
    async fn run_model_query_rejected_cache_write_projection_matches_tracker_record() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            crate::cost::CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let pricing = Arc::new(std::collections::HashMap::from([(
            "custom".to_string(),
            std::collections::HashMap::from([
                ("test-model.input".to_string(), 0.27),
                ("test-model.cached_input".to_string(), 0.027),
                ("test-model.cache_write".to_string(), 0.54),
                ("test-model.output".to_string(), 1.10),
            ]),
        )]));
        let ctx = ToolLoopCostTrackingContext::new(tracker, pricing);
        // A semantically empty terminal response is billed but never
        // accepted: exactly the rejected-attempt shape under test.
        let provider = DirectResponseProvider {
            response: ChatResponse {
                text: Some(String::new()),
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    input_tokens: Some(5_000),
                    output_tokens: Some(200),
                    cached_input_tokens: Some(4_000),
                    cache_creation_input_tokens: Some(1_000),
                    ..Default::default()
                }),
                reasoning_content: None,
            },
        };
        let messages = [ChatMessage::user("hi")];
        let mut summaries = Vec::new();
        let error = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                direct_access(&provider)
                    .run_model_query(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        &mut summaries,
                    )
                    .await
                    .expect_err("semantic-empty direct response must fail")
            })
            .await;

        assert!(
            error
                .chain()
                .any(|cause| cause.is::<SemanticEmptyTerminalCompletion>())
        );
        // The rejected summary's projected cost must equal what settlement
        // actually wrote to the tracker ledger for the same attempt.
        assert_eq!(summaries.len(), 1);
        assert!(!summaries[0].accepted);
        assert_eq!(summaries[0].input_tokens, Some(5_000));
        assert_eq!(summaries[0].cached_input_tokens, Some(4_000));
        assert_eq!(summaries[0].output_tokens, Some(200));
        let projected = summaries[0].cost_usd.expect("rejected cost is priced");
        let stored = std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
            .expect("costs.jsonl should be written");
        let record: zeroclaw_config::cost::types::CostRecord =
            serde_json::from_str(stored.lines().next().expect("one record")).unwrap();
        assert_eq!(record.usage.cache_creation_input_tokens, 1_000);
        assert!(
            (projected - record.usage.cost_usd).abs() < 1e-12,
            "rejected projection must match the settled tracker record"
        );

        // Both must price the write band at the write premium.
        let expected = (1_000.0 * 0.54 + 4_000.0 * 0.027 + 200.0 * 1.10) / 1_000_000.0;
        assert!(
            (projected - expected).abs() < 1e-12,
            "projection must price cache writes at the write rate"
        );
    }

    #[tokio::test]
    async fn run_model_query_rejects_direct_semantic_empty_text_before_accepted_accounting() {
        let messages = [ChatMessage::user("hi")];
        for text in ["", " \n\t", "<think>internal reasoning</think>"] {
            let provider = DirectResponseProvider {
                response: ChatResponse {
                    text: Some(text.to_string()),
                    tool_calls: Vec::new(),
                    usage: Some(TokenUsage {
                        input_tokens: Some(80),
                        output_tokens: Some(5),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        ..Default::default()
                    }),
                    reasoning_content: None,
                },
            };
            let ctx = ToolLoopCostTrackingContext::usage_only();
            let turn_usage = Arc::clone(&ctx.turn_usage);
            let error = TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(Some(ctx), async {
                    direct_access(&provider)
                        .run_model_query(
                            ChatRequest {
                                messages: &messages,
                                tools: None,
                                thinking_level: None,
                                thinking: None,
                            },
                            &mut Vec::new(),
                        )
                        .await
                        .expect_err("direct semantic-empty response must fail")
                })
                .await;

            assert!(
                error
                    .chain()
                    .any(|cause| cause.is::<SemanticEmptyTerminalCompletion>())
            );
            let recorded = *turn_usage.lock();
            assert_eq!(recorded.input_tokens, 80, "case {text:?}");
            assert_eq!(recorded.output_tokens, 5, "case {text:?}");
            assert_eq!(recorded.last_input_tokens, 0, "case {text:?}");
        }
    }

    #[tokio::test]
    async fn run_model_query_keeps_direct_tool_only_response_valid() {
        let provider = DirectResponseProvider {
            response: ChatResponse {
                text: None,
                tool_calls: vec![ToolCall {
                    id: "call_1".to_string(),
                    name: "read_file".to_string(),
                    arguments: "{}".to_string(),
                    extra_content: None,
                }],
                usage: Some(TokenUsage {
                    input_tokens: Some(80),
                    output_tokens: Some(5),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
            },
        };
        let messages = [ChatMessage::user("hi")];
        let ctx = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = Arc::clone(&ctx.turn_usage);

        let response = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                direct_access(&provider)
                    .run_model_query(
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        &mut Vec::new(),
                    )
                    .await
            })
            .await
            .expect("a direct tool-only response remains valid");

        assert!(response.has_tool_calls());
        let recorded = *turn_usage.lock();
        assert_eq!(recorded.input_tokens, 80);
        assert_eq!(recorded.output_tokens, 5);
        assert_eq!(recorded.last_input_tokens, 80);
    }
}
