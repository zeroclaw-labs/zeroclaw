//! Turn-loop control-flow outcomes: cancellation and model-switch errors.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

/// Callback type for checking if model has been switched during tool execution.
/// Returns Some((model_provider, model)) if a switch was requested, None otherwise.
pub type ModelSwitchCallback = Arc<Mutex<Option<(String, String)>>>;

/// The provider/model label and resolved route limits for the most recent LLM
/// call in a tool loop. Written every dispatching iteration so the last value
/// reflects the final route, including a per-call vision switch.
///
/// After server-side fallback, `model` can name the reported serving model
/// while `context_limits` remain those of the dispatched route. If the serving
/// model is not established, `model` retains the route's selected model.
#[derive(Clone, Debug)]
pub struct ServedRoute {
    pub provider_name: String,
    pub model: String,
    pub context_limits: zeroclaw_config::schema::ResolvedContextLimits,
}

/// Shared sink a caller hands the loop to observe the final serving route.
/// `None` on paths that do not return serving-route metadata (tests, sub-turns).
pub type ServedRouteSink = Arc<Mutex<Option<ServedRoute>>>;

tokio::task_local! {
    /// Pending model switch for one active tool loop. The loop owns this state;
    /// tools only borrow the current task-local handle while they execute.
    static MODEL_SWITCH_REQUEST: ModelSwitchCallback;

    /// Provider profiles that a model-issued switch may target in this tool
    /// loop. This is separate from the general provider-attempt scope so
    /// unrelated tools keep their own network and provider policies.
    static MODEL_SWITCH_PROVIDER_ALLOWLIST: Option<Arc<HashSet<String>>>;
}

#[doc(hidden)]
pub fn current_model_switch_state() -> anyhow::Result<ModelSwitchCallback> {
    MODEL_SWITCH_REQUEST.try_with(Arc::clone).map_err(|_| {
        anyhow::Error::msg("model_switch is only available inside an active agent turn")
    })
}

pub(crate) async fn scope_model_switch_state<F>(state: ModelSwitchCallback, future: F) -> F::Output
where
    F: std::future::Future,
{
    MODEL_SWITCH_REQUEST.scope(state, future).await
}

pub(crate) fn model_switch_provider_allowed(provider_ref: &str) -> bool {
    MODEL_SWITCH_PROVIDER_ALLOWLIST
        .try_with(|allowed| {
            allowed
                .as_ref()
                .is_none_or(|allowed| allowed.contains(provider_ref))
        })
        .unwrap_or(true)
}

/// The provider profiles the current tool loop may attempt, for a child run
/// started from one of its tools to inherit. `None` outside a restricted loop.
pub(crate) fn current_provider_allowlist() -> Option<Arc<HashSet<String>>> {
    MODEL_SWITCH_PROVIDER_ALLOWLIST
        .try_with(Clone::clone)
        .ok()
        .flatten()
}

pub(crate) async fn scope_model_switch_provider_allowlist<F>(
    allowed: Option<Arc<HashSet<String>>>,
    future: F,
) -> F::Output
where
    F: std::future::Future,
{
    MODEL_SWITCH_PROVIDER_ALLOWLIST.scope(allowed, future).await
}

#[derive(Debug)]
pub struct ToolLoopCancelled;

impl std::fmt::Display for ToolLoopCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tool loop cancelled")
    }
}

impl std::error::Error for ToolLoopCancelled {}

pub fn is_tool_loop_cancelled(err: &anyhow::Error) -> bool {
    // A cancellation can coexist with a separate accounting failure. Treating
    // the combined error as cancellation-only would discard that failure at
    // the Agent and RPC boundaries.
    if err
        .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
        .is_some()
        || err.chain().any(|source| {
            source.is::<crate::agent::cost::OperationSettlementFailure>()
                || source.is::<zeroclaw_goal::accounting::GoalAccountingFailure>()
        })
    {
        return false;
    }
    err.chain().any(|source| source.is::<ToolLoopCancelled>())
}

/// The provider repeatedly emitted malformed internal tool-call protocol.
///
/// This is a semantic turn failure: the transport completed, but the requested
/// tool work could not be parsed and therefore was not executed.
#[derive(Debug)]
pub struct MalformedToolProtocolExhausted;

impl std::fmt::Display for MalformedToolProtocolExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("provider exhausted malformed tool-protocol retries")
    }
}

impl std::error::Error for MalformedToolProtocolExhausted {}

/// The complete provider-facing request cannot fit the active model's capacity.
#[derive(Debug)]
pub struct ContextWindowExceeded {
    /// The count the refusal was decided on: the raw estimate, scaled up by
    /// the calibration ratio when provider-reported usage supplied one.
    pub estimated_tokens: usize,
    pub model_context_window: usize,
    /// The same request's raw estimate, before calibration. The shares below
    /// are parts of this total, never of `estimated_tokens`.
    pub raw_estimated_tokens: usize,
    /// Raw estimate of the leading system messages' share of the request.
    pub system_tokens: usize,
    /// Raw estimate of the native tool schemas' share of the request; `0`
    /// when the request carried no native tools.
    pub tool_schema_tokens: usize,
    /// `true` when `model_context_window` is the unconfigured-model
    /// compatibility stub (possibly raised to the operator's budget), not a
    /// configured capacity. The "choose a model with a larger context window"
    /// advice does not apply then — raising `max_context_tokens` is the
    /// remediation the operator can actually perform.
    pub window_is_compatibility_fallback: bool,
}

impl ContextWindowExceeded {
    /// Operator-facing account of what filled the window.
    ///
    /// The `Display` text is the localized user-facing remediation and
    /// deliberately carries no numbers, which left the operator's own log line
    /// empty: the one place the cause should be recoverable said nothing.
    ///
    /// Every share is in raw-estimate units and the conversation share is the
    /// remainder of the raw total. Calibration against provider-reported usage
    /// is shown as its own term instead of being folded into any share: folded
    /// into the conversation, a 2x correction on a schema-heavy request would
    /// report a long conversation and point the operator at the wrong fix.
    #[must_use]
    pub fn breakdown(&self) -> String {
        let conversation = self
            .raw_estimated_tokens
            .saturating_sub(self.system_tokens)
            .saturating_sub(self.tool_schema_tokens);
        let calibration = self
            .estimated_tokens
            .saturating_sub(self.raw_estimated_tokens);
        let calibration = if calibration > 0 {
            format!(", calibration +{calibration}")
        } else {
            String::new()
        };
        format!(
            "context window exceeded: ~{} tokens against a {}-token window \
             (system prompt ~{}, tool schemas ~{}, conversation ~{}{}); request not sent",
            self.estimated_tokens,
            self.model_context_window,
            self.system_tokens,
            self.tool_schema_tokens,
            conversation,
            calibration,
        )
    }
}

impl std::fmt::Display for ContextWindowExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let key = if self.window_is_compatibility_fallback {
            "turn-context-window-unconfigured-error"
        } else {
            "turn-context-window-exceeded-error"
        };
        f.write_str(&crate::i18n::get_required_cli_string(key))
    }
}

impl std::error::Error for ContextWindowExceeded {}

pub fn context_window_exceeded_from_error(err: &anyhow::Error) -> Option<&ContextWindowExceeded> {
    err.chain()
        .find_map(|source| source.downcast_ref::<ContextWindowExceeded>())
}

/// The non-droppable request floor meets or exceeds the operator's context
/// token budget. The floor is the system messages plus the native tool
/// definitions serialized into the same provider request — no history trim
/// can remove either share — so the turn is refused before any provider call
/// instead of dispatching a request the budget already rejects.
#[derive(Debug)]
pub struct SystemPromptFloorExceedsBudget {
    /// The measured floor in tokens: system-prompt messages plus native tool
    /// schema tokens when the request carries tool definitions.
    pub system_floor_tokens: usize,
    pub context_token_budget: usize,
}

impl std::fmt::Display for SystemPromptFloorExceedsBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::i18n::get_required_cli_string_with_args(
            "turn-system-floor-exceeds-budget-error",
            &[
                ("floor", &self.system_floor_tokens.to_string()),
                ("budget", &self.context_token_budget.to_string()),
            ],
        ))
    }
}

impl std::error::Error for SystemPromptFloorExceedsBudget {}

impl SystemPromptFloorExceedsBudget {
    /// Operator-facing remediation naming the measured floor and the resolved
    /// budget; the log record and the refusal share this exact wording.
    #[must_use]
    pub fn remediation(&self) -> String {
        crate::agent::history::context_floor_remediation(
            self.system_floor_tokens,
            self.context_token_budget,
        )
    }
}

#[derive(Debug)]
pub(crate) struct StreamInterruptedAfterOutput {
    /// Conservative signal for manual follow-up, never permission to replay.
    pub(crate) check_tool_effects: bool,
    pub(crate) partial_text: String,
    pub(crate) message: String,
    pub(crate) usage: Option<zeroclaw_providers::traits::TokenUsage>,
    pub(crate) cause: zeroclaw_providers::ReliableProviderTerminalFailure,
}

/// Already guarded text that was never emitted, separate from both the
/// diagnostic and the committed stream history.
pub(crate) struct NativeIncompletePreview(pub(crate) String);

impl std::fmt::Display for NativeIncompletePreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("incomplete native provider response")
    }
}

impl std::fmt::Debug for NativeIncompletePreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeIncompletePreview")
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for StreamInterruptedAfterOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StreamInterruptedAfterOutput {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

/// A stream completed without a final response after the provider reported
/// tool work it had already executed. Replaying the request could repeat those
/// side effects, so this bypasses the normal non-streaming fallback.
#[derive(Debug)]
pub(crate) struct StreamPreExecutedToolsWithoutFinalResponse {
    pub(crate) usage: Option<zeroclaw_providers::traits::TokenUsage>,
}

impl std::fmt::Display for StreamPreExecutedToolsWithoutFinalResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("provider stream ended after provider-executed tools without a final response")
    }
}

impl std::error::Error for StreamPreExecutedToolsWithoutFinalResponse {}

/// A completed stream that contains neither final text nor native tool calls.
/// Its reported usage survives the error boundary so retries and fallback do
/// not hide already-billed provider work from turn cost accounting.
#[derive(Debug)]
pub(crate) struct StreamSemanticEmptyCompletion {
    pub(crate) usage: Option<zeroclaw_providers::traits::TokenUsage>,
}

impl std::fmt::Display for StreamSemanticEmptyCompletion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("provider stream completed without final text or tool calls")
    }
}

impl std::error::Error for StreamSemanticEmptyCompletion {}

/// Whether a turn error has the canonical semantic-empty terminal reason.
pub fn is_semantic_empty_terminal_completion(err: &anyhow::Error) -> bool {
    err.chain().any(|source| {
        source.is::<zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion>()
            || source.is::<StreamSemanticEmptyCompletion>()
            || source.is::<zeroclaw_providers::ReliableSemanticEmptyCompletion>()
    })
}

/// Render the canonical user-facing failure at a delivery boundary.
pub fn semantic_empty_terminal_completion_message(agent_name: Option<&str>) -> String {
    semantic_empty_terminal_completion_message_with_renderer(agent_name, render_cli_string)
}

type CliStringRenderer = fn(&str, &[(&str, &str)]) -> String;

fn render_cli_string(key: &str, args: &[(&str, &str)]) -> String {
    if args.is_empty() {
        crate::i18n::get_required_cli_string(key)
    } else {
        crate::i18n::get_required_cli_string_with_args(key, args)
    }
}

fn semantic_empty_terminal_completion_message_with_renderer(
    agent_name: Option<&str>,
    render: CliStringRenderer,
) -> String {
    match agent_name {
        Some(agent_name) => render(
            "cli-delegate-error-invalid-semantic-completion",
            &[("agent_name", agent_name)],
        ),
        None => render("cli-agent-error-invalid-semantic-completion", &[]),
    }
}

fn pre_executed_tools_without_final_response_message(
    agent_name: Option<&str>,
    render: CliStringRenderer,
) -> String {
    match agent_name {
        Some(agent_name) => render(
            "cli-delegate-error-incomplete-after-provider-tools",
            &[("agent_name", agent_name)],
        ),
        None => render("cli-agent-error-incomplete-after-provider-tools", &[]),
    }
}

fn reliable_provider_terminal_failure_message_with_renderer(
    failure: &zeroclaw_providers::ReliableProviderTerminalFailure,
    render: CliStringRenderer,
) -> String {
    use zeroclaw_providers::ReliableProviderTerminalFailureKind;

    match failure.kind() {
        ReliableProviderTerminalFailureKind::ContextWindow => {
            render("cli-agent-error-provider-context-window", &[])
        }
        ReliableProviderTerminalFailureKind::CredentialsMissing => match failure.provider() {
            Some(provider) => render(
                "cli-agent-error-provider-credentials-missing-named",
                &[("provider", provider)],
            ),
            None => render("cli-agent-error-provider-credentials-missing", &[]),
        },
        ReliableProviderTerminalFailureKind::Authentication => match failure.provider() {
            Some(provider) => render(
                "cli-agent-error-provider-authentication-named",
                &[("provider", provider)],
            ),
            None => render("cli-agent-error-provider-authentication", &[]),
        },
        ReliableProviderTerminalFailureKind::RateLimited => {
            render("cli-agent-error-provider-rate-limited", &[])
        }
        ReliableProviderTerminalFailureKind::ProviderServer => {
            render("cli-agent-error-provider-server", &[])
        }
        ReliableProviderTerminalFailureKind::ModelNotFound => {
            render("cli-agent-error-provider-model-not-found", &[])
        }
        ReliableProviderTerminalFailureKind::ClientRequest => {
            render("cli-agent-error-provider-client-request", &[])
        }
        ReliableProviderTerminalFailureKind::Connection => match failure.endpoint() {
            Some(endpoint) if failure.endpoint_is_local() => render(
                "cli-agent-error-provider-connection-local",
                &[("endpoint", endpoint)],
            ),
            Some(endpoint) => render(
                "cli-agent-error-provider-connection-remote",
                &[("endpoint", endpoint)],
            ),
            None => render("cli-agent-error-provider-connection", &[]),
        },
        ReliableProviderTerminalFailureKind::Timeout => {
            render("cli-agent-error-provider-timeout", &[])
        }
        ReliableProviderTerminalFailureKind::StreamIdleTimeout => {
            match failure.stream_idle_timeout_secs() {
                Some(seconds) => {
                    let seconds = seconds.to_string();
                    render(
                        "cli-agent-error-provider-stream-idle-timeout",
                        &[("seconds", &seconds)],
                    )
                }
                None => render(
                    "cli-agent-error-provider-stream-idle-timeout-unspecified",
                    &[],
                ),
            }
        }
        ReliableProviderTerminalFailureKind::Other => {
            render("cli-agent-error-provider-generic", &[])
        }
    }
}

/// Map typed terminal-delivery failures to their Fluent user-facing message.
pub fn terminal_completion_error_message(
    err: &anyhow::Error,
    agent_name: Option<&str>,
) -> Option<String> {
    terminal_completion_error_message_with_renderer(err, agent_name, render_cli_string)
}

fn terminal_completion_error_message_with_renderer(
    err: &anyhow::Error,
    agent_name: Option<&str>,
    render: CliStringRenderer,
) -> Option<String> {
    if let Some(incomplete) = zeroclaw_providers::anthropic_incomplete_from_error(err) {
        use zeroclaw_api::model_provider::AnthropicIncompleteReason;
        let key = match incomplete.reason {
            AnthropicIncompleteReason::OutputLimit => "cli-agent-error-provider-output-limit",
            AnthropicIncompleteReason::InvalidTerminal => {
                "cli-agent-error-provider-invalid-terminal"
            }
        };
        return Some(render(key, &[]));
    }
    if let Some(exceeded) = context_window_exceeded_from_error(err) {
        let key = if exceeded.window_is_compatibility_fallback {
            "turn-context-window-unconfigured-error"
        } else {
            "turn-context-window-exceeded-error"
        };
        return Some(render(key, &[]));
    }
    // The fail-closed budget refusal never reaches a provider, so a cron job
    // that dies on it must surface the same remediation as an interactive
    // turn instead of the generic provider-failure projection below.
    if let Some(floor) = err
        .chain()
        .find_map(|source| source.downcast_ref::<SystemPromptFloorExceedsBudget>())
    {
        return Some(render(
            "turn-system-floor-exceeds-budget-error",
            &[
                ("floor", &floor.system_floor_tokens.to_string()),
                ("budget", &floor.context_token_budget.to_string()),
            ],
        ));
    }
    // A refusal that is still the final cause sits beneath Reliable's
    // envelopes; it needs safety-specific guidance rather than the generic
    // provider-failure projection. A later non-refusal failure replaces it as
    // the final cause and keeps the generic projection below.
    if zeroclaw_providers::model_refusal_from_error(err).is_some() {
        return Some(render("cli-agent-error-provider-refusal", &[]));
    }
    // The ordinary server/timeout messages invite a retry. Once output
    // was delivered, repeating the original request could repeat work.
    // Prefer explicit follow-up guidance while keeping the typed cause,
    // usage and committed text unchanged. Never grant replay here.
    if let Some(interrupted) = err
        .chain()
        .find_map(|source| source.downcast_ref::<StreamInterruptedAfterOutput>())
    {
        use zeroclaw_providers::ReliableProviderTerminalFailureKind as Kind;
        if matches!(
            interrupted.cause.kind(),
            Kind::Connection | Kind::Timeout | Kind::StreamIdleTimeout | Kind::ProviderServer
        ) {
            let key =
                if interrupted.check_tool_effects || interrupted.partial_text.trim().is_empty() {
                    "turn-interrupted-verify-work"
                } else {
                    "turn-interrupted-continue-text"
                };
            return Some(render(key, &[]));
        }
    }
    if let Some(failure) = err.chain().find_map(|source| {
        source.downcast_ref::<zeroclaw_providers::ReliableProviderTerminalFailure>()
    }) {
        return Some(reliable_provider_terminal_failure_message_with_renderer(
            failure, render,
        ));
    }
    if is_semantic_empty_terminal_completion(err) {
        return Some(semantic_empty_terminal_completion_message_with_renderer(
            agent_name, render,
        ));
    }
    if err
        .chain()
        .any(|source| source.is::<MalformedToolProtocolExhausted>())
    {
        return Some(render("channel-runtime-malformed-tool-output", &[]));
    }
    err.chain()
        .any(|source| source.is::<StreamPreExecutedToolsWithoutFinalResponse>())
        .then(|| pre_executed_tools_without_final_response_message(agent_name, render))
}

#[cfg(test)]
pub(crate) fn terminal_completion_error_message_in_english(
    err: &anyhow::Error,
    agent_name: Option<&str>,
) -> Option<String> {
    terminal_completion_error_message_with_renderer(
        err,
        agent_name,
        crate::i18n::get_english_cli_string_with_args,
    )
}

/// Render a safeguard fallback as display-only text at a runtime delivery
/// boundary. The provider-owned notice is the canonical accepted-route fact;
/// this helper only resolves its localized presentation when a caller needs a
/// text surface (direct Agent, CLI, RPC, or ACP).
pub fn append_safeguard_fallback_notice(
    mut response: String,
    notice: Option<&zeroclaw_providers::SafeguardFallbackNotice>,
) -> String {
    let Some(notice) = notice else {
        return response;
    };
    let key = match notice.kind {
        zeroclaw_providers::SafeguardFallbackKind::ServerSide => {
            "channel-runtime-safeguard-footer-server"
        }
        zeroclaw_providers::SafeguardFallbackKind::ClientSide => {
            "channel-runtime-safeguard-footer-client"
        }
        zeroclaw_providers::SafeguardFallbackKind::ClientAndServer => {
            "channel-runtime-safeguard-footer-client-server"
        }
    };
    response.push_str("\n\n---\n");
    response.push_str(&crate::i18n::get_required_cli_string_with_args(
        key,
        &[
            ("requested", notice.requested_model.as_str()),
            ("served", notice.served_model.as_str()),
        ],
    ));
    response
}

#[derive(Debug)]
pub(crate) struct StreamCancelledAfterOutput {
    pub(crate) partial_text: String,
    pub(crate) usage: Option<zeroclaw_providers::traits::TokenUsage>,
    cause: ToolLoopCancelled,
}

impl StreamCancelledAfterOutput {
    pub(crate) fn with_usage(
        partial_text: String,
        usage: Option<zeroclaw_providers::traits::TokenUsage>,
    ) -> Self {
        Self {
            partial_text,
            usage,
            cause: ToolLoopCancelled,
        }
    }
}

impl std::fmt::Display for StreamCancelledAfterOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tool loop cancelled after streamed output")
    }
}

impl std::error::Error for StreamCancelledAfterOutput {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

/// Cancellation before caller-visible output. The cause remains the canonical
/// tool-loop cancellation while usage survives for rejected accounting.
#[derive(Debug)]
pub(crate) struct StreamCancelledWithUsage {
    pub(crate) usage: Option<zeroclaw_providers::traits::TokenUsage>,
    cause: ToolLoopCancelled,
}

impl StreamCancelledWithUsage {
    pub(crate) fn new(usage: Option<zeroclaw_providers::traits::TokenUsage>) -> Self {
        Self {
            usage,
            cause: ToolLoopCancelled,
        }
    }
}

impl std::fmt::Display for StreamCancelledWithUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tool loop cancelled")
    }
}

impl std::error::Error for StreamCancelledWithUsage {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

#[derive(Debug)]
pub struct ModelSwitchRequested {
    pub model_provider: String,
    pub model: String,
}

impl std::fmt::Display for ModelSwitchRequested {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "model switch requested to {} {}",
            self.model_provider, self.model
        )
    }
}

impl std::error::Error for ModelSwitchRequested {}

/// A loop running with `LoopKnobs::yield_to_steering` stopped after a tool
/// round because steering is waiting. The round's messages are already in the
/// canonical buffer; `display_text` is the text the round showed, for the
/// caller to commit before it starts the steered round. `reported_usage` is
/// the last request's provider-reported usage, for the caller to hand to the
/// resumed run so its token calibration carries over.
#[derive(Debug)]
pub(crate) struct SteeringPending {
    pub(crate) display_text: String,
    pub(crate) reported_usage: Option<super::ReportedRequestUsage>,
}

impl std::fmt::Display for SteeringPending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tool loop yielded to pending steering")
    }
}

impl std::error::Error for SteeringPending {}

pub fn is_model_switch_requested(err: &anyhow::Error) -> Option<(String, String)> {
    err.chain()
        .filter_map(|source| source.downcast_ref::<ModelSwitchRequested>())
        .map(|e| (e.model_provider.clone(), e.model.clone()))
        .next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_stream_guidance_preserves_typed_causes_and_omits_payloads() {
        use zeroclaw_providers::ReliableProviderTerminalFailureKind as Kind;
        for (kind, tools, text, key) in [
            (
                Kind::Timeout,
                false,
                "private",
                "turn-interrupted-continue-text",
            ),
            (
                Kind::StreamIdleTimeout,
                false,
                "private",
                "turn-interrupted-continue-text",
            ),
            (
                Kind::Connection,
                true,
                "private",
                "turn-interrupted-verify-work",
            ),
            (
                Kind::ProviderServer,
                false,
                "",
                "turn-interrupted-verify-work",
            ),
            (
                Kind::RateLimited,
                true,
                "private",
                "cli-agent-error-provider-rate-limited",
            ),
        ] {
            let error = anyhow::Error::new(StreamInterruptedAfterOutput {
                check_tool_effects: tools,
                partial_text: text.into(),
                usage: None,
                message: "private diagnostic".into(),
                cause: zeroclaw_providers::ReliableProviderTerminalFailure::new(
                    kind,
                    None,
                    "private details".into(),
                ),
            })
            .context("wrapper");
            let message = terminal_completion_error_message_in_english(&error, None)
                .expect("interruption should be classified through context");
            assert_eq!(
                message,
                crate::i18n::get_english_cli_string_with_args(key, &[])
            );
            assert!(!message.contains("private"));
            assert_eq!(
                error
                    .downcast_ref::<StreamInterruptedAfterOutput>()
                    .unwrap()
                    .cause
                    .kind(),
                kind
            );
        }
    }

    #[test]
    fn context_window_error_preserves_its_typed_cause_and_localized_projection() {
        let error = anyhow::Error::new(ContextWindowExceeded {
            estimated_tokens: 40_000,
            model_context_window: 32_768,
            raw_estimated_tokens: 40_000,
            system_tokens: 6_000,
            tool_schema_tokens: 9_000,
            window_is_compatibility_fallback: false,
        })
        .context("private prompt and provider diagnostics");
        let exceeded = context_window_exceeded_from_error(&error).expect("typed inner cause");
        assert_eq!(exceeded.estimated_tokens, 40_000);
        assert_eq!(exceeded.model_context_window, 32_768);
        assert_eq!(
            exceeded.to_string(),
            crate::i18n::get_required_cli_string("turn-context-window-exceeded-error"),
        );
        let delivered = terminal_completion_error_message(&error, Some("delegate-a"))
            .expect("typed capacity failure must have a safe terminal projection");
        assert_eq!(
            delivered,
            crate::i18n::get_required_cli_string("turn-context-window-exceeded-error")
        );
        assert!(!delivered.contains("private prompt"));
        let untyped = anyhow::Error::msg("context window exceeded");
        assert!(context_window_exceeded_from_error(&untyped).is_none());
        assert!(terminal_completion_error_message(&untyped, None).is_none());
    }

    #[test]
    fn system_floor_refusal_projects_its_remediation_at_terminal_completion() {
        let error = anyhow::Error::new(SystemPromptFloorExceedsBudget {
            system_floor_tokens: 143_448,
            context_token_budget: 40_000,
        });
        let delivered = terminal_completion_error_message(&error, Some("cron-job"))
            .expect("floor refusal must have a terminal projection");
        assert_eq!(
            delivered,
            crate::i18n::get_required_cli_string_with_args(
                "turn-system-floor-exceeds-budget-error",
                &[("floor", "143448"), ("budget", "40000")],
            ),
        );
    }

    /// When the refused window is the unconfigured-model compatibility stub,
    /// the refusal must not advise choosing a larger model: the window number
    /// was sized from the operator's budget, so raising `max_context_tokens`
    /// is the remediation that actually helps.
    #[test]
    fn context_window_fallback_window_names_budget_remediation() {
        let error = anyhow::Error::new(ContextWindowExceeded {
            estimated_tokens: 45_000,
            model_context_window: 40_000,
            raw_estimated_tokens: 45_000,
            system_tokens: 6_000,
            tool_schema_tokens: 9_000,
            window_is_compatibility_fallback: true,
        });
        let exceeded = context_window_exceeded_from_error(&error).expect("typed inner cause");
        assert_eq!(
            exceeded.to_string(),
            crate::i18n::get_required_cli_string("turn-context-window-unconfigured-error"),
        );
        let delivered = terminal_completion_error_message(&error, None)
            .expect("typed capacity failure must have a safe terminal projection");
        assert_eq!(
            delivered,
            crate::i18n::get_required_cli_string("turn-context-window-unconfigured-error")
        );
        assert!(
            delivered.contains("max_context_tokens"),
            "the fallback-window remediation must name max_context_tokens: {delivered:?}"
        );
    }

    /// The floor refusal must be a typed, user-communicable error: the turn
    /// stops before the provider call and the delivered text names the
    /// remediation instead of a raw diagnostic string.
    #[test]
    fn prompt_budget_cap_floor_refusal_is_typed_and_localized() {
        let error = anyhow::Error::new(SystemPromptFloorExceedsBudget {
            system_floor_tokens: 143_448,
            context_token_budget: 40_000,
        });
        let typed = error
            .chain()
            .find_map(|source| source.downcast_ref::<SystemPromptFloorExceedsBudget>())
            .expect("floor refusal must keep its typed cause");
        assert_eq!(typed.system_floor_tokens, 143_448);
        assert_eq!(typed.context_token_budget, 40_000);
        let delivered = typed.to_string();
        assert_eq!(
            delivered,
            crate::i18n::get_required_cli_string_with_args(
                "turn-system-floor-exceeds-budget-error",
                &[("floor", "143448"), ("budget", "40000")],
            ),
        );
        assert!(
            !delivered.is_empty() && !delivered.contains("Fluent"),
            "floor refusal must render a real localized message: {delivered:?}"
        );
        assert!(
            delivered.contains("143448") && delivered.contains("40000"),
            "floor refusal must interpolate the measured floor and budget: {delivered:?}"
        );
    }

    /// The operator line must say what filled the window. An empty cause is
    /// what made a long-running failure unrecoverable from the journal.
    #[test]
    fn context_window_breakdown_names_every_share_and_the_window() {
        let exceeded = ContextWindowExceeded {
            estimated_tokens: 132_000,
            model_context_window: 131_072,
            raw_estimated_tokens: 132_000,
            system_tokens: 13_400,
            tool_schema_tokens: 11_000,
            window_is_compatibility_fallback: false,
        };
        let line = exceeded.breakdown();
        for expected in [
            "~132000 tokens",
            "131072-token window",
            "system prompt ~13400",
            "tool schemas ~11000",
            "conversation ~107600",
            "request not sent",
        ] {
            assert!(line.contains(expected), "missing {expected:?} in {line:?}");
        }
        assert!(
            !line.contains("calibration"),
            "an uncalibrated count has no correction to show: {line:?}"
        );
    }

    /// A calibrated total must not be attributed to the conversation. On a
    /// schema-heavy request, a 2x correction folded into the remainder would
    /// report a long conversation and point the operator at the wrong fix.
    #[test]
    fn context_window_breakdown_shows_calibration_apart_from_every_share() {
        let exceeded = ContextWindowExceeded {
            estimated_tokens: 49_000,
            model_context_window: 32_768,
            raw_estimated_tokens: 24_500,
            system_tokens: 13_400,
            tool_schema_tokens: 11_000,
            window_is_compatibility_fallback: false,
        };
        let line = exceeded.breakdown();
        for expected in [
            "~49000 tokens",
            "system prompt ~13400",
            "tool schemas ~11000",
            "conversation ~100",
            "calibration +24500",
        ] {
            assert!(line.contains(expected), "missing {expected:?} in {line:?}");
        }
    }

    /// Raw shares that exceed the raw total, which only inconsistent inputs
    /// could produce, must clamp rather than underflow.
    #[test]
    fn context_window_breakdown_never_underflows() {
        let exceeded = ContextWindowExceeded {
            estimated_tokens: 100,
            model_context_window: 50,
            raw_estimated_tokens: 100,
            system_tokens: 80,
            tool_schema_tokens: 80,
            window_is_compatibility_fallback: false,
        };
        assert!(exceeded.breakdown().contains("conversation ~0"));
    }

    #[test]
    fn tool_loop_cancelled_display() {
        let err = ToolLoopCancelled;
        assert_eq!(err.to_string(), "tool loop cancelled");
    }

    #[test]
    fn is_tool_loop_cancelled_direct() {
        let err = anyhow::Error::new(ToolLoopCancelled);
        assert!(is_tool_loop_cancelled(&err));
    }

    #[test]
    fn cancellation_with_accounting_failure_is_not_cancellation_only() {
        let combined = crate::agent::cost::with_settlement_failure(
            anyhow::Error::new(ToolLoopCancelled),
            anyhow::Error::msg("fixture settlement failed"),
        );
        assert!(!is_tool_loop_cancelled(&combined));
        assert!(
            combined
                .chain()
                .any(|cause| cause.is::<ToolLoopCancelled>())
        );
        assert!(combined.to_string().contains("fixture settlement failed"));
        assert!(combined.to_string().contains("tool loop cancelled"));

        let incomplete = anyhow::Error::new(ToolLoopCancelled).context(
            zeroclaw_goal::accounting::GoalAccountingFailure::incomplete(
                zeroclaw_goal::task::GoalAccountingState::OutcomeUnknown,
                false,
            ),
        );
        assert!(!is_tool_loop_cancelled(&incomplete));
        assert!(
            incomplete
                .chain()
                .any(|cause| cause.is::<ToolLoopCancelled>())
        );
    }

    #[test]
    fn is_tool_loop_cancelled_unrelated_error_returns_false() {
        let err = anyhow::Error::msg("some other error");
        assert!(!is_tool_loop_cancelled(&err));
    }

    #[test]
    fn terminal_completion_diagnostics_are_stable_english() {
        let direct = zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion;
        let stream = StreamSemanticEmptyCompletion { usage: None };
        let provider_tools = StreamPreExecutedToolsWithoutFinalResponse { usage: None };

        assert_eq!(
            direct.to_string(),
            "provider completed without final text or tool calls"
        );
        assert_eq!(
            stream.to_string(),
            "provider stream completed without final text or tool calls"
        );
        assert_eq!(
            provider_tools.to_string(),
            "provider stream ended after provider-executed tools without a final response"
        );
    }

    #[test]
    fn semantic_empty_cause_uses_the_fluent_delivery_projection() {
        let error =
            anyhow::Error::new(zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion);
        assert!(is_semantic_empty_terminal_completion(&error));
        assert_eq!(
            terminal_completion_error_message_in_english(&error, None),
            Some("The model provider returned an invalid semantic completion.".to_string())
        );
    }

    #[test]
    fn reliable_provider_cause_uses_localized_delivery_without_retry_envelope() {
        use zeroclaw_providers::{
            ReliableProviderTerminalFailure, ReliableProviderTerminalFailureKind,
        };

        let diagnostic = "All model providers/models failed after 3 failure event(s). Events: \
                          event 1 (retry 1/3): retryable";
        let error = anyhow::Error::new(ReliableProviderTerminalFailure::new(
            ReliableProviderTerminalFailureKind::Connection,
            Some("http://127.0.0.1:11434/v1/chat/completions".to_string()),
            diagnostic.to_string(),
        ));

        assert_eq!(error.to_string(), diagnostic);
        assert_eq!(
            terminal_completion_error_message_in_english(&error, None),
            Some(
                "The local model server at http://127.0.0.1:11434/v1/chat/completions is \
                 unavailable. Start it or update the endpoint."
                    .to_string()
            )
        );
        assert!(
            !terminal_completion_error_message_in_english(&error, None)
                .expect("typed provider failure must project")
                .contains("All model providers/models failed")
        );
    }

    #[test]
    fn reliable_provider_cause_distinguishes_remote_endpoint_guidance() {
        use zeroclaw_providers::{
            ReliableProviderTerminalFailure, ReliableProviderTerminalFailureKind,
        };

        let error = anyhow::Error::new(ReliableProviderTerminalFailure::new(
            ReliableProviderTerminalFailureKind::Connection,
            Some("https://api.example.com/v1/chat/completions".to_string()),
            "All model providers/models failed after 1 failure event(s).".to_string(),
        ));

        assert_eq!(
            terminal_completion_error_message_in_english(&error, None),
            Some(
                "Cannot reach the model provider at https://api.example.com/v1/chat/completions. \
                 Check network access or choose another provider."
                    .to_string()
            )
        );
    }

    #[test]
    fn reliable_context_window_cause_uses_concise_delivery_message() {
        use zeroclaw_providers::{
            ReliableProviderTerminalFailure, ReliableProviderTerminalFailureKind,
        };

        let error = anyhow::Error::new(ReliableProviderTerminalFailure::new(
            ReliableProviderTerminalFailureKind::ContextWindow,
            None,
            "Request exceeds model context window. Failed after 1 failure event(s).".to_string(),
        ));

        assert_eq!(
            terminal_completion_error_message_in_english(&error, None),
            Some(
                "The request is too large for the selected model. Reduce the conversation or choose \
                 a model with a larger context window."
                    .to_string()
            )
        );
    }

    #[test]
    fn reliable_provider_failure_kinds_use_their_fluent_messages() {
        use zeroclaw_providers::{
            ReliableProviderTerminalFailure, ReliableProviderTerminalFailureKind,
        };

        let cases = [
            (
                ReliableProviderTerminalFailureKind::ContextWindow,
                "cli-agent-error-provider-context-window",
            ),
            (
                ReliableProviderTerminalFailureKind::CredentialsMissing,
                "cli-agent-error-provider-credentials-missing",
            ),
            (
                ReliableProviderTerminalFailureKind::Authentication,
                "cli-agent-error-provider-authentication",
            ),
            (
                ReliableProviderTerminalFailureKind::RateLimited,
                "cli-agent-error-provider-rate-limited",
            ),
            (
                ReliableProviderTerminalFailureKind::ProviderServer,
                "cli-agent-error-provider-server",
            ),
            (
                ReliableProviderTerminalFailureKind::ModelNotFound,
                "cli-agent-error-provider-model-not-found",
            ),
            (
                ReliableProviderTerminalFailureKind::ClientRequest,
                "cli-agent-error-provider-client-request",
            ),
            (
                ReliableProviderTerminalFailureKind::Connection,
                "cli-agent-error-provider-connection",
            ),
            (
                ReliableProviderTerminalFailureKind::Timeout,
                "cli-agent-error-provider-timeout",
            ),
            (
                ReliableProviderTerminalFailureKind::StreamIdleTimeout,
                "cli-agent-error-provider-stream-idle-timeout-unspecified",
            ),
            (
                ReliableProviderTerminalFailureKind::Other,
                "cli-agent-error-provider-generic",
            ),
        ];

        for (kind, key) in cases {
            let error = anyhow::Error::new(ReliableProviderTerminalFailure::new(
                kind,
                None,
                "All model providers/models failed after 1 failure event(s).".to_string(),
            ));

            assert_eq!(
                terminal_completion_error_message_in_english(&error, None),
                Some(crate::i18n::get_english_cli_string_with_args(key, &[])),
                "{kind:?} must use its dedicated Fluent message"
            );
        }
    }

    #[test]
    fn stream_idle_timeout_uses_idle_specific_fluent_message() {
        use zeroclaw_providers::ReliableProviderTerminalFailure;

        let idle = anyhow::Error::new(ReliableProviderTerminalFailure::from_error(
            &anyhow::Error::msg(
                "no data from provider for 300s (stream idle timeout; raise timeout_secs above 300s to wait longer): operation timed out",
            ),
        ));
        let idle_message = terminal_completion_error_message_in_english(&idle, None)
            .expect("stream idle timeout must project a user-facing message");
        assert_eq!(
            idle_message,
            crate::i18n::get_english_cli_string_with_args(
                "cli-agent-error-provider-stream-idle-timeout",
                &[("seconds", "300")],
            )
        );
        assert!(idle_message.contains("no data for 300 s"));
        assert!(idle_message.contains("stream idle timeout"));
        assert!(!idle_message.contains("The selected model provider timed out."));

        let request = anyhow::Error::new(ReliableProviderTerminalFailure::from_error(
            &anyhow::Error::msg("request timed out while waiting for provider"),
        ));
        assert_eq!(
            terminal_completion_error_message_in_english(&request, None),
            Some(crate::i18n::get_english_cli_string_with_args(
                "cli-agent-error-provider-timeout",
                &[],
            ))
        );

        let wrapped = anyhow::Error::new(zeroclaw_api::model_provider::StreamError::Http(
            "no data from provider for 480s (stream idle timeout; raise timeout_secs above 480s to wait longer): operation timed out"
                .to_string(),
        ))
        .context("model_provider stream error");
        let wrapped_failure =
            anyhow::Error::new(ReliableProviderTerminalFailure::from_error(&wrapped));
        assert_eq!(
            terminal_completion_error_message_in_english(&wrapped_failure, None),
            Some(crate::i18n::get_english_cli_string_with_args(
                "cli-agent-error-provider-stream-idle-timeout",
                &[("seconds", "480")],
            ))
        );
    }

    #[test]
    fn reliable_provider_credentials_messages_include_configured_provider() {
        use zeroclaw_providers::{
            ReliableProviderTerminalFailure, ReliableProviderTerminalFailureKind,
        };

        let missing = anyhow::Error::new(
            ReliableProviderTerminalFailure::new(
                ReliableProviderTerminalFailureKind::CredentialsMissing,
                None,
                "full retry diagnostic".to_string(),
            )
            .with_provider("custom.truefoundry"),
        );
        let rejected = anyhow::Error::new(
            ReliableProviderTerminalFailure::new(
                ReliableProviderTerminalFailureKind::Authentication,
                None,
                "full retry diagnostic".to_string(),
            )
            .with_provider("custom.truefoundry"),
        );

        assert_eq!(
            terminal_completion_error_message_in_english(&missing, None),
            Some(
                "The model provider custom.truefoundry has no configured credentials. Add its API key or choose another provider."
                    .to_string()
            )
        );
        assert_eq!(
            terminal_completion_error_message_in_english(&rejected, None),
            Some(
                "The model provider custom.truefoundry rejected its credentials. Check the configured credentials."
                    .to_string()
            )
        );
    }

    #[test]
    fn disk_catalog_override_changes_delivery_not_the_diagnostic() {
        let error =
            anyhow::Error::new(zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion);
        let disk_override =
            "cli-agent-error-invalid-semantic-completion = Réponse terminale invalide.\n";
        let delivered = crate::i18n::get_disk_override_cli_string_for_test(
            "fr",
            disk_override,
            "cli-agent-error-invalid-semantic-completion",
            &[],
        );

        assert_eq!(delivered, "Réponse terminale invalide.");
        assert_eq!(
            error.to_string(),
            "provider completed without final text or tool calls"
        );
    }

    #[test]
    fn stream_cancelled_after_output_display() {
        let e = StreamCancelledAfterOutput::with_usage("partial text".to_string(), None);
        assert_eq!(e.to_string(), "tool loop cancelled after streamed output");
        assert_eq!(e.partial_text, "partial text");
    }

    #[test]
    fn stream_cancelled_after_output_source_chains_to_tool_loop_cancelled() {
        use std::error::Error;
        let e = StreamCancelledAfterOutput::with_usage(String::new(), None);
        let source = e.source().expect("must have source");
        assert!(source.is::<ToolLoopCancelled>());
    }

    #[test]
    fn is_tool_loop_cancelled_recognizes_stream_cancelled_after_output() {
        let e = anyhow::Error::new(StreamCancelledAfterOutput::with_usage(
            "txt".to_string(),
            None,
        ));
        assert!(is_tool_loop_cancelled(&e));
    }

    const REFUSAL_GUIDANCE: &str = "The model's safety system declined this request. Rephrase it, \
                                    or configure fallback_models on the provider to auto-switch \
                                    models.";

    fn private_refusal() -> zeroclaw_api::model_provider::ModelRefusalError {
        zeroclaw_api::model_provider::ModelRefusalError {
            requested_model: "claude-primary".into(),
            category: Some("private-category".into()),
            usage: None,
            attempted_candidate: None,
            attempted_candidate_index: None,
        }
    }

    #[test]
    fn refusal_final_cause_projects_safety_guidance_beneath_reliable_envelopes() {
        use zeroclaw_providers::{
            ReliableProviderTerminalFailure, ReliableProviderTerminalFailureKind,
        };

        // Production shape: Reliable classifies the refusal as an ordinary
        // terminal failure and keeps the typed refusal as its cause.
        let error = anyhow::Error::new(
            ReliableProviderTerminalFailure::new(
                ReliableProviderTerminalFailureKind::Other,
                None,
                "All model providers/models failed after 1 failure event(s).".to_string(),
            )
            .with_terminal_cause(anyhow::Error::new(private_refusal())),
        );

        let message = terminal_completion_error_message_in_english(&error, None)
            .expect("an exhausted refusal must project a user-facing message");
        assert_eq!(message, REFUSAL_GUIDANCE);
        assert!(!message.contains("private-category"));
    }

    #[test]
    fn later_non_refusal_final_cause_keeps_generic_projection() {
        use zeroclaw_providers::{
            ReliableProviderTerminalFailure, ReliableProviderTerminalFailureKind,
        };

        let error = anyhow::Error::new(
            ReliableProviderTerminalFailure::new(
                ReliableProviderTerminalFailureKind::Other,
                None,
                "All model providers/models failed after 2 failure event(s).".to_string(),
            )
            .with_terminal_cause(anyhow::Error::msg("500 later provider failure")),
        );

        assert_eq!(
            terminal_completion_error_message_in_english(&error, None),
            Some(crate::i18n::get_english_cli_string_with_args(
                "cli-agent-error-provider-generic",
                &[]
            ))
        );
    }

    #[test]
    fn streamed_refusal_cause_projects_safety_guidance() {
        let error = anyhow::Error::new(zeroclaw_api::model_provider::StreamError::ModelRefusal(
            Box::new(private_refusal()),
        ));

        let message = terminal_completion_error_message_in_english(&error, None)
            .expect("a streamed refusal must project a user-facing message");
        assert_eq!(message, REFUSAL_GUIDANCE);
        assert!(!message.contains("private-category"));
    }
}
