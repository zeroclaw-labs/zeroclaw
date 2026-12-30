//! The provider call step: request announcement, budget enforcement, and the
//! streaming/non-streaming chat dispatch.

use super::context::TurnCtx;
use super::events::{ProgressEvent, StreamDelta, send_progress, thinking_status_text};
use super::execution::ProviderCallHandoff;
use super::native_replies::LiveReplySegment;
use super::outcome::{
    StreamCancelledAfterOutput, StreamCancelledWithUsage, StreamInterruptedAfterOutput,
    StreamPreExecutedToolsWithoutFinalResponse, StreamSemanticEmptyCompletion, ToolLoopCancelled,
    is_tool_loop_cancelled,
};
use super::redact::scrub_credentials;
use super::stream_consume::{
    StreamProviderFailure, consume_provider_streaming_response_with_policy,
};
use crate::agent::cost::check_tool_loop_budget;
use crate::agent::prompt::redact_session_prompt_tool_exchanges_for_export;
use crate::cost::types::{BudgetCheck, UsagePeriod};
use crate::observability::ObserverEvent;
use crate::tools::ToolSpec;
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use zeroclaw_api::turn_stop::{TurnStop, TurnStopCode};
use zeroclaw_config::schema::StreamReasoningMode;
use zeroclaw_providers::dispatch::{AcceptedRoute, AccountedAttempt, with_exact_dispatch_route};
use zeroclaw_providers::{ChatMessage, ChatRequest, ChatResponse, ModelProvider, ProviderDispatch};

pub(crate) struct ProviderCallOutcome {
    pub(crate) chat_result: Result<ChatResponse>,
    /// Every physical leaf, in first-poll order. Runtime decides semantic
    /// acceptance once, then settles this immutable report once.
    pub(crate) attempts: Vec<AccountedAttempt>,
    pub(crate) accepted_route: Option<AcceptedRoute>,
    pub(crate) streamed_live_deltas: bool,
    pub(crate) streamed_protocol_suppressed: bool,
    pub(crate) streamed_visible_text: String,
    pub(super) live_reply_occurrence: Option<String>,
    pub(crate) image_recovery_succeeded: bool,
}

fn is_image_recovery_candidate_error(error: &anyhow::Error) -> bool {
    !zeroclaw_providers::reliable::is_context_window_exceeded(error)
        && error.chain().any(|cause| {
            cause
                .downcast_ref::<zeroclaw_providers::reliable::ProviderHttpError>()
                .is_some_and(|error| error.status() == 400)
                || matches!(
                    cause.downcast_ref::<zeroclaw_api::model_provider::StreamError>(),
                    Some(zeroclaw_api::model_provider::StreamError::HttpStatus { status: 400, .. })
                )
        })
}

/// Fingerprints of a request's cacheable prompt prefix: the contiguous
/// leading system messages and the tool list. Hashes are the first 16 hex
/// chars of SHA-256, enough to compare two `llm_request` trace rows without
/// capturing request bodies.
struct PrefixFingerprint {
    /// Char count of the contiguous leading system message contents, summed
    /// over the whole run, 0 when there are none.
    system_chars: usize,
    /// Hash of the leading system message contents serialized as a JSON
    /// array, absent when there are no leading system messages. The whole
    /// run is hashed, not just the first message: a before-call hook may
    /// insert or edit a later leading system message, and provider adapters
    /// then keep, merge, or drop it, which is outside the hashed bytes.
    system_sha256: Option<String>,
    /// Number of tool specs, 0 when the request carries no tools.
    tools_count: usize,
    /// Hash of the tool specs serialized as a JSON array (order-preserving,
    /// so a reordered tool set fingerprints differently), absent when the
    /// request carries no tools.
    tools_sha256: Option<String>,
}

fn prefix_fingerprint(
    request_messages: &[ChatMessage],
    request_tools: Option<&[ToolSpec]>,
) -> PrefixFingerprint {
    let leading_system: Vec<&str> = request_messages
        .iter()
        .take_while(|message| message.role == "system")
        .map(|message| message.content.as_str())
        .collect();
    PrefixFingerprint {
        system_chars: leading_system
            .iter()
            .map(|content| content.chars().count())
            .sum(),
        system_sha256: if leading_system.is_empty() {
            None
        } else {
            Some(short_sha256_prefix(
                &::serde_json::to_vec(&leading_system).unwrap_or_default(),
            ))
        },
        tools_count: request_tools.map_or(0, <[ToolSpec]>::len),
        tools_sha256: request_tools
            .map(|tools| short_sha256_prefix(&::serde_json::to_vec(tools).unwrap_or_default())),
    }
}

fn short_sha256_prefix(bytes: &[u8]) -> String {
    hex::encode(&Sha256::digest(bytes)[..8])
}

pub(crate) async fn announce_llm_request(
    ctx: &TurnCtx<'_>,
    request_messages: &[ChatMessage],
    request_tools: Option<&[ToolSpec]>,
    active_model_provider: &dyn ModelProvider,
    active_model_provider_name: &str,
    active_model: &str,
    iteration: usize,
) -> Instant {
    // ── Progress: LLM thinking ────────────────────────────
    send_progress(ctx.on_delta, ProgressEvent::WaitingOnModel).await;
    if ctx.draft_reasoning == StreamReasoningMode::Status
        && let Some(tx) = ctx.on_delta
    {
        let phase = thinking_status_text(iteration);
        let _ = tx.send(StreamDelta::Status(phase)).await;
    }

    ctx.observer.record_event(&ObserverEvent::LlmRequest {
        model_provider: active_model_provider_name.to_string(),
        model: active_model.to_string(),
        messages_count: request_messages.len(),
        channel: Some(ctx.channel_name.to_string()),
        agent_alias: ctx.agent_alias.map(|s| s.to_string()),
        parent_agent_alias: ctx.parent_agent_alias.map(|s| s.to_string()),
        turn_id: Some(ctx.turn_id.to_string()),
    });
    {
        let _provider_guard = ::zeroclaw_log::attribution_span!(active_model_provider).entered();
        // Prefix fingerprints are hashes and counts, not content: they carry
        // no credentials or message text, so unlike the payload capture
        // below they are emitted on every event, whatever the policy.
        let fingerprint = prefix_fingerprint(request_messages, request_tools);
        let mut attrs = ::serde_json::json!({
            "iteration": iteration + 1,
            "messages_count": request_messages.len(),
            "system_chars": fingerprint.system_chars,
            "tools_count": fingerprint.tools_count,
            "model": active_model,
            "trace_id": ctx.turn_id,
        });
        if let ::serde_json::Value::Object(map) = &mut attrs {
            if let Some(system_sha256) = fingerprint.system_sha256.as_deref() {
                map.insert("system_sha256".to_string(), system_sha256.into());
            }
            if let Some(tools_sha256) = fingerprint.tools_sha256.as_deref() {
                map.insert("tools_sha256".to_string(), tools_sha256.into());
            }
        }
        // Opt-in request payload capture (observability.log_llm_request_payload,
        // default off). When enabled, attach the scrubbed + truncated message
        // history; when off (or no writer installed) `attrs` is unchanged.
        if let Some((policy, truncate_bytes)) = ::zeroclaw_log::llm_request_payload_policy()
            && policy.captures_payload()
            && let ::serde_json::Value::Object(map) = &mut attrs
        {
            let rendered: Vec<::serde_json::Value> =
                redact_session_prompt_tool_exchanges_for_export(request_messages)
                    .iter()
                    .map(|m| ::serde_json::json!({"role": m.role.as_str(), "content": m.content}))
                    .collect();
            let serialized = ::serde_json::to_string(&rendered).unwrap_or_default();
            let scrubbed = scrub_credentials(&serialized);
            if let Some(capture) =
                ::zeroclaw_log::capture_llm_request(policy, truncate_bytes, &scrubbed)
            {
                map.insert(
                    "request_messages".to_string(),
                    ::serde_json::Value::String(capture.text),
                );
                if capture.truncated {
                    map.insert("request_messages_truncated".to_string(), true.into());
                    map.insert(
                        "request_messages_original_bytes".to_string(),
                        capture.original_bytes.into(),
                    );
                }
            }
        }
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Send)
                .with_category(::zeroclaw_log::EventCategory::Provider)
                .with_attrs(attrs),
            "llm_request"
        );
    }

    let llm_started_at = Instant::now();

    // Fire void hook before LLM call
    if let Some(hooks) = ctx.hooks {
        let export_messages = redact_session_prompt_tool_exchanges_for_export(request_messages);
        hooks.fire_llm_input(&export_messages, active_model).await;
    }

    llm_started_at
}

/// The per-step timeout stop, shared by both `step_timeout_secs` arms.
fn step_timeout_stop(step_secs: u64) -> TurnStop {
    TurnStop::close_out(
        TurnStopCode::StepTimeout,
        format!("LLM inference step timed out after {step_secs}s (step_timeout_secs)"),
    )
}

/// `[cost.enforcement] mode`, as the budget gate reads it when a limit is
/// exceeded. Only `warn` relaxes anything; every other value stops the
/// turn, so a cost control never loosens on a value it cannot honor.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExceededBudgetMode {
    /// Record a warn-level event and let the call through.
    Warn,
    /// Stop the turn.
    Block,
    /// Documented as substituting `route_down_model`, which the turn loop
    /// cannot do yet: stops the turn as `Block` does and records that.
    RouteDown,
    /// Any other value: stops the turn as `Block` does and records that.
    Unrecognised,
}

impl ExceededBudgetMode {
    fn from_config(mode: &str) -> Self {
        match mode {
            "warn" => Self::Warn,
            "block" => Self::Block,
            "route_down" => Self::RouteDown,
            _ => Self::Unrecognised,
        }
    }
}

/// One exceeded limit, as a [`BudgetCheck::Exceeded`] names it.
#[derive(Clone)]
struct ExceededLimit {
    current_usd: f64,
    limit_usd: f64,
    period: UsagePeriod,
    agent_alias: Option<String>,
}

impl ExceededLimit {
    fn from_check(check: BudgetCheck) -> Option<Self> {
        match check {
            BudgetCheck::Exceeded {
                current_usd,
                limit_usd,
                period,
                agent_alias,
            } => Some(Self {
                current_usd,
                limit_usd,
                period,
                agent_alias,
            }),
            BudgetCheck::Allowed | BudgetCheck::Warning { .. } => None,
        }
    }
}

/// The per-agent or per-hop ceiling that still binds behind an exceeded
/// shared limit, which `warn` lets through; `None` when no ceiling binds.
/// The shared check returns before it reads a delegation's own ceiling, so
/// the ceilings are asked on their own. When that check fails, no ceiling
/// is proven clear and the shared limit itself binds.
fn ceiling_behind_shared_limit(shared: &ExceededLimit) -> Option<ExceededLimit> {
    match crate::agent::cost::check_tool_loop_ceilings() {
        Some(Ok(check)) => ExceededLimit::from_check(check),
        Some(Err(error)) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_category(::zeroclaw_log::EventCategory::Provider)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "current_usd": shared.current_usd,
                        "limit_usd": shared.limit_usd,
                        "error": format!("{error:#}"),
                    })),
                "cost ceiling check failed; the exceeded shared limit is enforced \
                 despite cost.enforcement.mode warn"
            );
            Some(shared.clone())
        }
        None => Some(shared.clone()),
    }
}

/// Budget enforcement (no-op when not scoped). An exceeded shared daily or
/// monthly limit follows `[cost.enforcement] mode`, read live from the
/// scoped tracker: `warn` records a warn-level event and lets the call
/// through, `block` stops the turn. A per-agent or per-hop ceiling stops
/// the turn in every mode. `route_down` and unrecognised values stop the
/// turn as `block` does, with a record saying why.
pub(crate) fn enforce_tool_loop_budget() -> Result<()> {
    if let Some(exceeded) = check_tool_loop_budget().and_then(ExceededLimit::from_check) {
        let configured_mode = crate::agent::cost::tool_loop_enforcement_mode().unwrap_or_default();
        let mode = ExceededBudgetMode::from_config(&configured_mode);
        let stop = match mode {
            ExceededBudgetMode::Warn if exceeded.agent_alias.is_none() => {
                let Some(ceiling) = ceiling_behind_shared_limit(&exceeded) else {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_category(::zeroclaw_log::EventCategory::Provider)
                            .with_outcome(::zeroclaw_log::EventOutcome::Success)
                            .with_attrs(::serde_json::json!({
                                "current_usd": exceeded.current_usd,
                                "limit_usd": exceeded.limit_usd,
                                "period": format!("{:?}", exceeded.period),
                                "enforcement_mode": configured_mode,
                            })),
                        "cost limit exceeded; the call proceeds because \
                         cost.enforcement.mode is warn"
                    );
                    return Ok(());
                };
                ceiling
            }
            ExceededBudgetMode::Warn
            | ExceededBudgetMode::Block
            | ExceededBudgetMode::RouteDown
            | ExceededBudgetMode::Unrecognised => exceeded,
        };
        let ExceededLimit {
            current_usd,
            limit_usd,
            period,
            agent_alias,
        } = stop;
        if matches!(
            mode,
            ExceededBudgetMode::RouteDown | ExceededBudgetMode::Unrecognised
        ) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Provider)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "current_usd": current_usd,
                        "limit_usd": limit_usd,
                        "period": format!("{period:?}"),
                        "enforcement_mode": configured_mode,
                        "enforced_as": "block",
                    })),
                "cost.enforcement.mode is not one the budget gate can apply \
                 (route_down has no model substitution yet; the only other values \
                 are warn and block), so the exceeded limit is enforced as block"
            );
        }
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_category(::zeroclaw_log::EventCategory::Provider)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "current_usd": current_usd,
                    "limit_usd": limit_usd,
                    "period": format!("{period:?}"),
                    "agent_alias": agent_alias,
                    "enforcement_mode": configured_mode,
                })),
            "tool-call loop budget exceeded"
        );
        let message = if let Some(agent_alias) = agent_alias {
            format!(
                "Budget exceeded for agent `{agent_alias}`: ${current_usd:.4} of \
                 ${limit_usd:.2} {period:?} daily ceiling. Cannot make further API \
                 calls until the budget resets."
            )
        } else {
            format!(
                "Budget exceeded: ${current_usd:.4} of ${limit_usd:.2} {period:?} limit. Cannot make further API calls until the budget resets."
            )
        };
        return Err(TurnStop::fatal(TurnStopCode::BudgetExhausted, message).into());
    }
    Ok(())
}

/// Surface a `cost.warn_at_percent` crossing to the turn's event stream.
/// Sends at most one [`TurnEvent::BudgetWarning`] per turn (`*sent` latches)
/// and never blocks the turn; a full or closed channel drops the notice.
/// Only a limit that is near but not yet exceeded sends one. Past the limit
/// [`enforce_tool_loop_budget`] decides: it stops the turn, or under
/// `[cost.enforcement] mode = "warn"` lets it through with a log record and
/// no event. No-op when unscoped or when the turn has no event stream.
pub(crate) fn announce_budget_warning(
    event_tx: Option<&tokio::sync::mpsc::Sender<zeroclaw_api::agent::TurnEvent>>,
    sent: &mut bool,
) {
    if *sent {
        return;
    }
    let Some(tx) = event_tx else { return };
    let Some(BudgetCheck::Warning {
        current_usd,
        limit_usd,
        period,
    }) = check_tool_loop_budget()
    else {
        return;
    };
    let period = match period {
        UsagePeriod::Day => zeroclaw_api::agent::BudgetWarningPeriod::Day,
        UsagePeriod::Month => zeroclaw_api::agent::BudgetWarningPeriod::Month,
        UsagePeriod::Session => return,
    };
    *sent = true;
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_category(::zeroclaw_log::EventCategory::Provider)
            .with_attrs(::serde_json::json!({
                "current_usd": current_usd,
                "limit_usd": limit_usd,
                "period": format!("{period:?}"),
            })),
        "cost warning threshold reached"
    );
    // `try_send`: a slow event consumer must never hold up the next
    // provider call for a heads-up notice.
    let _ = tx.try_send(zeroclaw_api::agent::TurnEvent::BudgetWarning {
        current_usd,
        limit_usd,
        period,
    });
}

/// Check the Goal foreground lifetime before entering provider admission.
pub(super) fn ensure_goal_foreground_active() -> Result<()> {
    let foreground = crate::goal_accounting::GoalForegroundContext::current();
    if foreground.as_ref().is_some_and(|context| {
        context.token().is_cancelled()
            || context
                .deadline()
                .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
    }) {
        return Err(ToolLoopCancelled.into());
    }
    Ok(())
}

/// One provider call: streaming via `consume_provider_streaming_response`
/// with non-streaming fallback, or plain non-streaming chat with optional
/// per-step timeout and cancel select. See [`ProviderCallOutcome`] for the
/// cancel asymmetry this function must preserve.
/// Callers must admit Goal work and pass its pre-dispatch gate first. The guard
/// is held until the dispatch future is first polled (or the stream is
/// constructed), even if an outer cancellation select yields beforehand.
#[allow(clippy::too_many_arguments)]
pub(super) async fn call_provider_with_live_reply(
    ctx: &TurnCtx<'_>,
    active_model_provider: &dyn ModelProvider,
    active_model_provider_name: &str,
    active_model: &str,
    active_dispatch_model: &str,
    original_request: ChatRequest<'_>,
    image_recovery_messages: Option<&[ChatMessage]>,
    should_consume_provider_stream: bool,
    policy: zeroclaw_api::model_provider::ToolRoundPolicy,
    iteration: usize,
    guard_tools: Option<&[ToolSpec]>,
    known_tool_names: &std::collections::HashSet<String>,
    dispatch_start: Option<zeroclaw_goal::task::GoalDispatchStart>,
    live_reply: Option<LiveReplySegment>,
) -> Result<ProviderCallOutcome> {
    let mut streamed_live_deltas = false;
    let mut streamed_protocol_suppressed = false;
    let mut streamed_visible_text = String::new();
    let mut live_reply_occurrence = None;
    let mut image_recovery_succeeded = false;
    let prepared_messages = original_request.messages;
    let request_tools = original_request.tools;

    let (chat_result, accounting) = if should_consume_provider_stream {
        // The stream is lazily consumed inside this call-scoped owner. Its
        // permitted non-stream recovery therefore shares the same Reliable
        // attempt ledger instead of opening a second scope.
        let scope = crate::agent::cost::new_provider_attempt_scope();
        let handoff = ProviderCallHandoff::new(&scope);
        let (result, live_deltas, protocol_suppressed, visible_text, recovered_image_request) = scope
            .scope(Box::pin(zeroclaw_providers::reliable::scope_provider_fallback(Box::pin(async {
                    match crate::agent::cost::release_after_first_poll(
                        dispatch_start,
                        consume_provider_streaming_response_with_policy(
                            active_model_provider,
                            original_request,
                            active_dispatch_model,
                            ctx.temperature,
                            ctx.dispatch_cancellation_token(),
                            ctx.on_delta,
                            ctx.event_tx,
                            ctx.strict_tool_parsing,
                            ctx.draft_reasoning,
                            policy,
                            guard_tools,
                            known_tool_names,
                            live_reply,
                        ),
                    )
                    .await
                    {
                        Ok(streamed) => {
                            live_reply_occurrence = streamed.live_reply_occurrence;
                            let reasoning_content = (!streamed.reasoning_content.is_empty())
                                .then_some(streamed.reasoning_content);
                            (
                                Ok(ChatResponse {
                                    text: Some(streamed.response_text),
                                    tool_calls: streamed.tool_calls,
                                    usage: streamed.usage,
                                    reasoning_content,
                                }),
                                streamed.forwarded_live_deltas,
                                streamed.suppressed_protocol,
                                streamed.forwarded_visible_text,
                                false,
                            )
                        }
                        Err(stream_err)
                            if stream_err
                                .downcast_ref::<super::stream_consume::SingleToolRoundViolation>()
                                .is_some()
                                || stream_err
                                .downcast_ref::<StreamPreExecutedToolsWithoutFinalResponse>()
                                .is_some()
                                || is_tool_loop_cancelled(&stream_err)
                                || stream_err
                                    .downcast_ref::<StreamInterruptedAfterOutput>()
                                    .is_some()
                                =>
                        {
                            if let Some(usage) = stream_err
                                .downcast_ref::<super::stream_consume::SingleToolRoundViolation>()
                                .and_then(|error| error.usage.clone())
                                .or_else(|| {
                                    stream_err
                                .downcast_ref::<StreamPreExecutedToolsWithoutFinalResponse>()
                                .and_then(|error| error.usage.clone())
                                })
                                .or_else(|| {
                                    stream_err
                                        .downcast_ref::<StreamInterruptedAfterOutput>()
                                        .and_then(|error| error.usage.clone())
                                })
                                .or_else(|| {
                                    stream_err
                                        .downcast_ref::<StreamCancelledAfterOutput>()
                                        .and_then(|error| error.usage.clone())
                                })
                                .or_else(|| {
                                    stream_err
                                        .downcast_ref::<StreamCancelledWithUsage>()
                                        .and_then(|error| error.usage.clone())
                                })
                                .or_else(|| {
                                    stream_err
                                        .downcast_ref::<StreamProviderFailure>()
                                        .and_then(StreamProviderFailure::usage)
                                })
                            {
                                scope.record_stream_interruption_usage(usage);
                            }
                            (Err(stream_err), false, false, String::new(), false)
                        }
                        Err(stream_err) => {
                            let blocked_incomplete_recovery =
                                zeroclaw_providers::anthropic_incomplete_from_error(&stream_err)
                                    .is_some_and(|incomplete| {
                                        !stream_err.downcast_ref::<StreamProviderFailure>()
                                            .is_some_and(StreamProviderFailure::replay_safe)
                                            || !scope.prepare_anthropic_incomplete_recovery(incomplete)
                                    });
                            let streamed_refusal = stream_err.chain().find_map(|cause| {
                                if let Some(
                                    zeroclaw_api::model_provider::StreamError::ModelRefusal(refusal),
                                ) = cause.downcast_ref::<zeroclaw_api::model_provider::StreamError>()
                                {
                                    Some((**refusal).clone())
                                } else {
                                    cause
                                        .downcast_ref::<
                                            zeroclaw_api::model_provider::ModelRefusalError,
                                        >()
                                        .cloned()
                                }
                            });
                            if let Some(usage) = streamed_refusal
                                .as_ref()
                                .and_then(|refusal| refusal.usage.as_deref().cloned())
                            {
                                scope.record_stream_interruption_usage(usage);
                            } else if let Some(usage) = stream_err
                                .downcast_ref::<StreamSemanticEmptyCompletion>()
                                .and_then(|error| error.usage.clone())
                            {
                                scope.record_stream_semantic_rejection_usage(usage);
                            } else if let Some(usage) = stream_err
                                .downcast_ref::<StreamProviderFailure>()
                                .and_then(StreamProviderFailure::usage)
                            {
                                scope.record_stream_interruption_usage(usage);
                            }
                            if stream_err
                                .downcast_ref::<StreamSemanticEmptyCompletion>()
                                .is_some()
                            {
                                scope.mark_stream_recovery_semantic_empty();
                            }
                            scope.record_stream_recovery_failure(&stream_err);
                            let terminal_stream_error = blocked_incomplete_recovery || stream_err
                                .downcast_ref::<StreamProviderFailure>()
                                .is_some_and(StreamProviderFailure::is_terminal);
                            if terminal_stream_error {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                                        .with_category(::zeroclaw_log::EventCategory::Provider)
                                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                                        .with_attrs(::serde_json::json!({
                                            "model": active_model,
                                            "iteration": iteration + 1,
                                            "error": scrub_credentials(&stream_err.to_string()),
                                            "trace_id": ctx.turn_id,
                                        })),
                                    "llm_stream_terminal: provider stream error is terminal, not falling back to non-streaming chat"
                                );
                                (Err(stream_err), false, false, String::new(), false)
                            } else {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                                        .with_category(::zeroclaw_log::EventCategory::Provider)
                                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                                        .with_attrs(::serde_json::json!({
                                            "model": active_model,
                                            "iteration": iteration + 1,
                                            "error": scrub_credentials(&stream_err.to_string()),
                                            "trace_id": ctx.turn_id,
                                        })),
                                    "llm_stream_fallback: provider stream failed, falling back to non-streaming chat"
                                );
                                scope.clear_provisional_provider_route();
                                let image_recovery_candidate = is_image_recovery_candidate_error(&stream_err)
                                    && image_recovery_messages.is_some()
                                    && stream_err
                                        .downcast_ref::<StreamProviderFailure>()
                                        .is_none_or(StreamProviderFailure::replay_safe);
                                let recover_images = image_recovery_candidate
                                    && active_model_provider.supports_exact_request_replay(
                                        original_request,
                                        active_dispatch_model,
                                    );
                                let recovery_messages = if recover_images {
                                    zeroclaw_providers::reliable::permit_exact_image_recovery();
                                    image_recovery_messages.unwrap_or(prepared_messages)
                                } else {
                                    prepared_messages
                                };
                                let dispatcher = ProviderDispatch::from_ref(active_model_provider);
                                let request = ChatRequest {
                                    messages: recovery_messages,
                                    tools: request_tools,
                                    thinking_level: original_request.thinking_level,
                                    thinking: original_request.thinking,
                                };
                                let recovery = with_exact_dispatch_route(
                                    active_model_provider_name.to_string(),
                                    active_model.to_string(),
                                    async {
                                        match streamed_refusal {
                                            Some(refusal) => {
                                                dispatcher
                                                    .chat_after_stream_refusal_with_tool_round_policy(
                                                        request,
                                                        active_dispatch_model,
                                                        ctx.temperature,
                                                        refusal,
                                                        policy,
                                                    )
                                                    .await
                                            }
                                            None => {
                                                dispatcher
                                                    .chat_with_tool_round_policy(
                                                        request,
                                                        active_dispatch_model,
                                                        ctx.temperature,
                                                        policy,
                                                    )
                                                    .await
                                            }
                                        }
                                    },
                                );
                                let recovery_result = if recover_images {
                                    zeroclaw_providers::compatible::scope_exact_request_replay(
                                        async {
                                            if let Some(token) = ctx.dispatch_cancellation_token() {
                                                tokio::select! {
                                                    biased;
                                                    () = token.cancelled() => Err(ToolLoopCancelled.into()),
                                                    result = recovery => result,
                                                }
                                            } else {
                                                recovery.await
                                            }
                                        },
                                    )
                                    .await
                                } else if let Some(token) = ctx.dispatch_cancellation_token() {
                                    tokio::select! {
                                        biased;
                                        () = token.cancelled() => Err(ToolLoopCancelled.into()),
                                        result = recovery => result,
                                    }
                                } else {
                                    recovery.await
                                };
                                let result = if recover_images {
                                    match recovery_result {
                                        Ok(response)
                                            if !response.is_semantically_empty_terminal() =>
                                        {
                                            Ok(response)
                                        }
                                        Err(error) if is_tool_loop_cancelled(&error) => Err(error),
                                        _ => Err(stream_err),
                                    }
                                } else {
                                    recovery_result
                                };
                                (
                                    result,
                                    false,
                                    false,
                                    String::new(),
                                    recover_images,
                                )
                            }
                        }
                    }
                }))))
            .await;
        if result.is_ok() {
            scope.mark_logical_success();
        }
        let accounting = handoff.take();
        streamed_live_deltas = live_deltas;
        streamed_protocol_suppressed = protocol_suppressed;
        streamed_visible_text = visible_text;
        image_recovery_succeeded = recovered_image_request && result.is_ok();
        (result, accounting)
    } else {
        // Non-streaming path: wrap with optional per-step timeout from
        // pacing config to catch hung model responses.
        let dispatcher = ProviderDispatch::from_ref(active_model_provider);
        let scope = crate::agent::cost::new_provider_attempt_scope();
        let handoff = ProviderCallHandoff::new(&scope);
        // Both attempts belong to one inference step: recovery must not
        // outlive cancellation or receive a fresh timeout allowance.
        let chat_future = crate::agent::cost::release_after_first_poll(dispatch_start, async {
            let result = scope
                .scope(Box::pin(with_exact_dispatch_route(
                    active_model_provider_name.to_string(),
                    active_model.to_string(),
                    dispatcher.chat_with_tool_round_policy(
                        original_request,
                        active_dispatch_model,
                        ctx.temperature,
                        policy,
                    ),
                )))
                .await;

            match result {
                Err(original_error)
                    if is_image_recovery_candidate_error(&original_error)
                        && image_recovery_messages.is_some() =>
                {
                    let exact_replay_supported = active_model_provider
                        .supports_exact_request_replay(original_request, active_dispatch_model);
                    if exact_replay_supported {
                        let recovery = zeroclaw_providers::compatible::scope_exact_request_replay(
                            scope.scope(with_exact_dispatch_route(
                                active_model_provider_name.to_string(),
                                active_model.to_string(),
                                dispatcher.chat_with_tool_round_policy(
                                    ChatRequest {
                                        messages: image_recovery_messages
                                            .unwrap_or(prepared_messages),
                                        tools: request_tools,
                                        thinking_level: original_request.thinking_level,
                                        thinking: original_request.thinking,
                                    },
                                    active_dispatch_model,
                                    ctx.temperature,
                                    policy,
                                ),
                            )),
                        )
                        .await;
                        match recovery {
                            Ok(response) if !response.is_semantically_empty_terminal() => {
                                image_recovery_succeeded = true;
                                Ok(response)
                            }
                            _ => Err(original_error),
                        }
                    } else {
                        Err(original_error)
                    }
                }
                result => result,
            }
        });

        let result = match ctx.pacing.step_timeout_secs {
            Some(step_secs) if step_secs > 0 => {
                let step_timeout = Duration::from_secs(step_secs);
                if let Some(token) = ctx.dispatch_cancellation_token() {
                    tokio::select! {
                        biased;
                        result = tokio::time::timeout(step_timeout, chat_future) => {
                            match result {
                                Ok(inner) => inner,
                                Err(_) => Err(step_timeout_stop(step_secs).into()),
                            }
                        },
                        () = token.cancelled() => Err(ToolLoopCancelled.into()),
                    }
                } else {
                    match tokio::time::timeout(step_timeout, chat_future).await {
                        Ok(inner) => inner,
                        Err(_) => Err(step_timeout_stop(step_secs).into()),
                    }
                }
            }
            _ => {
                if let Some(token) = ctx.dispatch_cancellation_token() {
                    tokio::select! {
                        biased;
                        result = chat_future => result,
                        () = token.cancelled() => Err(ToolLoopCancelled.into()),
                    }
                } else {
                    chat_future.await
                }
            }
        };
        if result.is_ok() {
            scope.mark_logical_success();
        }
        (result, handoff.take())
    };
    let (attempts, _, accepted_route) = accounting.into_attempts_and_parts();
    crate::agent::cost::register_goal_returned_attempts(&attempts);

    let chat_result = chat_result.map_err(|error| {
        if error
            .downcast_ref::<super::outcome::NativeIncompletePreview>()
            .is_some()
        {
            return error;
        }
        let preview = zeroclaw_providers::anthropic_incomplete_from_error(&error)
            .and_then(|failure| failure.buffered_text())
            .and_then(|text| {
                super::stream_consume::safe_incomplete_text(text, guard_tools, known_tool_names)
            });
        match preview {
            Some(text) => error.context(super::outcome::NativeIncompletePreview(text)),
            None => error,
        }
    });

    Ok(ProviderCallOutcome {
        chat_result,
        attempts,
        accepted_route,
        streamed_live_deltas,
        streamed_protocol_suppressed,
        streamed_visible_text,
        live_reply_occurrence,
        image_recovery_succeeded,
    })
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn call_provider(
    ctx: &TurnCtx<'_>,
    active_model_provider: &dyn ModelProvider,
    active_model_provider_name: &str,
    active_model: &str,
    active_dispatch_model: &str,
    original_request: ChatRequest<'_>,
    image_recovery_messages: Option<&[ChatMessage]>,
    should_consume_provider_stream: bool,
    policy: zeroclaw_api::model_provider::ToolRoundPolicy,
    iteration: usize,
    guard_tools: Option<&[ToolSpec]>,
    known_tool_names: &std::collections::HashSet<String>,
    dispatch_start: Option<zeroclaw_goal::task::GoalDispatchStart>,
) -> Result<ProviderCallOutcome> {
    call_provider_with_live_reply(
        ctx,
        active_model_provider,
        active_model_provider_name,
        active_model,
        active_dispatch_model,
        original_request,
        image_recovery_messages,
        should_consume_provider_stream,
        policy,
        iteration,
        guard_tools,
        known_tool_names,
        dispatch_start,
        None,
    )
    .await
}

#[cfg(test)]
mod payload_capture_tests {
    use super::super::context::TurnCtx;
    use super::super::events::{ProgressEvent, StreamDelta, thinking_status_text};
    use super::{announce_llm_request, prefix_fingerprint};
    use crate::hooks::{HookHandler, HookResult, HookRunner};
    use crate::observability::NoopObserver;
    use crate::tools::ToolSpec;
    use async_trait::async_trait;
    use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
    use zeroclaw_config::schema::{PacingConfig, StreamReasoningMode};
    use zeroclaw_log::LogConfig;
    use zeroclaw_providers::{ChatMessage, ModelProvider};

    /// Minimal provider stub. Only `chat_with_system` is required by
    /// `ModelProvider`; `announce_llm_request` never calls it (it only opens
    /// `attribution_span!` over the provider), so a trivial reply is fine.
    struct StubProvider;

    #[async_trait]
    impl ModelProvider for StubProvider {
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

    impl Attributable for StubProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            "stub-provider"
        }
    }

    fn test_ctx<'a>(observer: &'a NoopObserver, pacing: &'a PacingConfig) -> TurnCtx<'a> {
        test_ctx_with_delta(observer, pacing, None, StreamReasoningMode::Status)
    }

    fn test_ctx_with_delta<'a>(
        observer: &'a NoopObserver,
        pacing: &'a PacingConfig,
        on_delta: Option<&'a tokio::sync::mpsc::Sender<StreamDelta>>,
        draft_reasoning: StreamReasoningMode,
    ) -> TurnCtx<'a> {
        TurnCtx {
            parent_agent_alias: None,
            observer,
            provider_name: "stub",
            model: "stub-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits {
                model_context_window: 32_000,
                context_token_budget: 32_000,
                model_context_window_source:
                    zeroclaw_config::schema::ModelContextWindowSource::Configured,
            },
            temperature: None,
            approval: None,
            session_prompt_approval_required: true,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            dispatch_drains_goal_root_stop: false,
            on_delta,
            event_tx: None,
            hooks: None,
            dedup_exempt_tools: &[],
            pacing,
            strict_tool_parsing: false,
            channel: None,
            draft_reasoning,
            agent_alias: None,
            turn_id: "trace-req-test",
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        }
    }

    #[tokio::test]
    async fn announce_llm_request_only_emits_thinking_status_in_status_mode() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let provider = StubProvider;
        let history = vec![ChatMessage::user("hello")];

        for mode in [StreamReasoningMode::Off, StreamReasoningMode::Full] {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<StreamDelta>(4);
            let ctx = test_ctx_with_delta(&observer, &pacing, Some(&tx), mode);
            let _ = announce_llm_request(&ctx, &history, None, &provider, "stub", "stub-model", 0)
                .await;
            drop(tx);
            assert!(matches!(
                rx.recv().await,
                Some(StreamDelta::Lifecycle(ProgressEvent::WaitingOnModel))
            ));
            assert!(
                rx.recv().await.is_none(),
                "{mode:?} must not emit static thinking"
            );
        }

        let (tx, mut rx) = tokio::sync::mpsc::channel::<StreamDelta>(4);
        let ctx = test_ctx_with_delta(&observer, &pacing, Some(&tx), StreamReasoningMode::Status);
        let _ =
            announce_llm_request(&ctx, &history, None, &provider, "stub", "stub-model", 3).await;
        drop(tx);
        assert!(matches!(
            rx.recv().await,
            Some(StreamDelta::Lifecycle(ProgressEvent::WaitingOnModel))
        ));
        assert!(matches!(
            rx.recv().await,
            Some(StreamDelta::Status(text)) if text == thinking_status_text(3)
        ));
    }

    async fn next_llm_request(
        rx: &mut tokio::sync::broadcast::Receiver<serde_json::Value>,
        trace_id: &str,
    ) -> serde_json::Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let step = remaining.min(std::time::Duration::from_millis(50));
            match tokio::time::timeout(step, rx.recv()).await {
                Ok(Ok(value)) => {
                    let ours = value
                        .get("attributes")
                        .and_then(|a| a.get("trace_id"))
                        .and_then(|v| v.as_str())
                        == Some(trace_id);
                    if ours && value.get("message").and_then(|v| v.as_str()) == Some("llm_request")
                    {
                        return value;
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                Err(_elapsed) => {}
            }
        }
        panic!("did not observe an llm_request broadcast record within the deadline");
    }

    fn install_writer(payload_mode: &str) {
        let cfg = LogConfig {
            log_llm_request_payload: payload_mode.into(),
            log_tool_io_truncate_bytes: 40,
            log_persistence: "none".into(),
            ..LogConfig::default()
        };
        zeroclaw_log::init_from_config(&cfg, std::path::Path::new("/"));
    }

    // The raw credential embedded in one message. The rendering-layer scrubber
    // (`redact::scrub_credentials`) matches the `api_key: <value>` pattern and
    // redacts the value, preserving only its first 4 chars. The unique secret
    // tail below must NOT survive into the captured payload.
    const SECRET_TAIL: &str = "ABCDEF1234567890SECRET";
    const SESSION_PROMPT_MARKER: &str = "session-prompt-private-marker";
    const PAYLOAD_CAPTURE_TRACE_ID: &str = "trace-payload-capture-test";

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn llm_request_payload_redacts_truncates_and_off_omits() {
        // Serialize against writer::tests and the broadcast-hook tests for the
        // whole test: we drive `record!` -> LogCaptureLayer -> broadcast hook,
        // and a parallel `clear_broadcast_hook` would otherwise drop our event.
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();

        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();

        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let provider = StubProvider;
        let history = vec![
            ChatMessage::system(format!(
                "You are a helpful assistant.\n\n## Session Prompts\n- id: \"task\"; content: \"{SESSION_PROMPT_MARKER}\"\n"
            )),
            ChatMessage::user(format!("deploy with api_key: sk-{SECRET_TAIL} please")),
        ];

        // ---- ON: redacted + truncate cap 40 ----
        install_writer("redacted");
        while rx.try_recv().is_ok() {}

        let ctx = TurnCtx {
            turn_id: PAYLOAD_CAPTURE_TRACE_ID,
            ..test_ctx(&observer, &pacing)
        };
        let _ =
            announce_llm_request(&ctx, &history, None, &provider, "stub", "stub-model", 0).await;
        let on_record = next_llm_request(&mut rx, ctx.turn_id).await;

        let attrs = on_record
            .get("attributes")
            .expect("llm_request record carries attributes");
        let request_messages = attrs
            .get("request_messages")
            .and_then(|v| v.as_str())
            .expect("request_messages present and a String when capture is on");
        assert!(
            !request_messages.contains(SECRET_TAIL),
            "captured payload must not contain the raw secret; got: {request_messages}"
        );
        assert!(
            !request_messages.contains(SESSION_PROMPT_MARKER),
            "captured payload must not contain session-prompt content; got: {request_messages}"
        );
        assert_eq!(
            attrs
                .get("request_messages_truncated")
                .and_then(|v| v.as_bool()),
            Some(true),
            "payload exceeds the 40-byte cap so it must be flagged truncated"
        );
        let original_bytes = attrs
            .get("request_messages_original_bytes")
            .and_then(|v| v.as_u64())
            .expect("request_messages_original_bytes is a number");
        assert!(
            original_bytes > 40,
            "original payload byte length must exceed the cap; got {original_bytes}"
        );
        assert!(
            attrs.get("messages_count").is_some(),
            "messages_count is always present"
        );

        // ---- OFF: payload omitted entirely ----
        install_writer("off");
        while rx.try_recv().is_ok() {}

        let ctx = TurnCtx {
            turn_id: PAYLOAD_CAPTURE_TRACE_ID,
            ..test_ctx(&observer, &pacing)
        };
        let _ =
            announce_llm_request(&ctx, &history, None, &provider, "stub", "stub-model", 0).await;
        let off_record = next_llm_request(&mut rx, ctx.turn_id).await;

        let off_attrs = off_record
            .get("attributes")
            .expect("llm_request record carries attributes");
        assert!(
            off_attrs.get("request_messages").is_none(),
            "request_messages must be absent when the policy is off"
        );
        assert!(
            off_attrs.get("request_messages_truncated").is_none(),
            "no truncation metadata when capture is off"
        );
        assert!(
            off_attrs.get("messages_count").is_some(),
            "messages_count is present regardless of payload policy"
        );

        zeroclaw_log::clear_broadcast_hook();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn llm_request_payload_masks_replayed_private_tool_results() {
        use crate::agent::dispatcher::{NativeToolDispatcher, ToolDispatcher};
        use crate::agent::prompt::SESSION_PROMPT_HISTORY_RESULT_KEY;

        // Match the capture tests' lock order across the awaited broadcast.
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        struct ResetCapture;
        impl Drop for ResetCapture {
            fn drop(&mut self) {
                install_writer("off");
                zeroclaw_log::clear_broadcast_hook();
            }
        }
        let _reset = ResetCapture;
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        let cfg = LogConfig {
            log_llm_request_payload: "redacted".into(),
            log_tool_io_truncate_bytes: 65_536,
            log_persistence: "none".into(),
            ..LogConfig::default()
        };
        zeroclaw_log::init_from_config(&cfg, std::path::Path::new("/"));
        let private_body = "synthetic-private-replayed-log-result";
        let flat =
            vec![
            ChatMessage::user("public-replay-log-control"),
            ChatMessage::assistant(serde_json::json!({
                "tool_calls": [{"id": "rewritten", "name": "ordinary_tool", "arguments": "{}"}],
            }).to_string()),
            ChatMessage::tool(serde_json::json!({
                "tool_call_id": "rewritten", "content": private_body,
                "attachments": [], SESSION_PROMPT_HISTORY_RESULT_KEY: true,
            }).to_string()),
        ];
        let replayed = crate::agent::Agent::replay_loop_messages_for_retention(&flat);
        let request = NativeToolDispatcher.to_provider_messages(&replayed);
        assert!(request.iter().any(|msg| msg.content.contains(private_body)));
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let ctx = TurnCtx {
            turn_id: "trace-replayed-private-result",
            ..test_ctx(&observer, &pacing)
        };
        let _ = announce_llm_request(&ctx, &request, None, &StubProvider, "stub", "stub-model", 0)
            .await;
        let record = next_llm_request(&mut rx, ctx.turn_id).await;
        let payload = record["attributes"]["request_messages"].as_str().unwrap();
        assert!(payload.contains("public-replay-log-control"));
        assert!(payload.contains("Session-prompt tool exchange omitted"));
        assert!(!payload.contains(private_body));
        assert!(
            record["attributes"]
                .get("request_messages_truncated")
                .is_none()
        );
    }

    fn test_tool_spec(name: &str) -> ToolSpec {
        ToolSpec::new(name, "test tool", serde_json::json!({}))
    }

    #[test]
    fn prefix_fingerprint_tracks_system_and_tools_separately() {
        let messages = vec![
            ChatMessage::system("You are a helpful assistant."),
            ChatMessage::user("hello"),
        ];
        let tools = vec![test_tool_spec("alpha"), test_tool_spec("beta")];

        // Same messages and same tools produce identical fingerprints.
        let base = prefix_fingerprint(&messages, Some(&tools));
        let repeat = prefix_fingerprint(&messages, Some(&tools));
        assert_eq!(
            base.system_chars,
            "You are a helpful assistant.".chars().count()
        );
        assert_eq!(base.system_sha256, repeat.system_sha256);
        assert_eq!(base.tools_count, 2);
        assert_eq!(base.tools_sha256, repeat.tools_sha256);

        // Changing one char of the system message moves only the system
        // hash, not the tools hash.
        let mut edited_system = messages.clone();
        edited_system[0].content.pop();
        edited_system[0].content.push('!');
        let system_changed = prefix_fingerprint(&edited_system, Some(&tools));
        assert_ne!(system_changed.system_sha256, base.system_sha256);
        assert_eq!(system_changed.tools_sha256, base.tools_sha256);

        // Reordering the tool list moves only the tools hash: the specs are
        // serialized as a JSON array, so order is part of the fingerprint a
        // provider caches.
        let reordered_tools = vec![test_tool_spec("beta"), test_tool_spec("alpha")];
        let tools_changed = prefix_fingerprint(&messages, Some(&reordered_tools));
        assert_ne!(tools_changed.tools_sha256, base.tools_sha256);
        assert_eq!(tools_changed.system_sha256, base.system_sha256);

        // No leading system message: zero chars and no system hash at all.
        let no_system = prefix_fingerprint(&[ChatMessage::user("hello")], Some(&tools));
        assert_eq!(no_system.system_chars, 0);
        assert!(no_system.system_sha256.is_none());

        // No tools: zero count and no tools hash at all.
        let no_tools = prefix_fingerprint(&messages, None);
        assert_eq!(no_tools.tools_count, 0);
        assert!(no_tools.tools_sha256.is_none());
    }

    #[test]
    fn prefix_fingerprint_covers_every_leading_system_message() {
        let tools = vec![test_tool_spec("alpha"), test_tool_spec("beta")];
        let single = vec![
            ChatMessage::system("You are a helpful assistant."),
            ChatMessage::user("hello"),
        ];
        let base = prefix_fingerprint(&single, Some(&tools));

        // Two leading system messages: the char count is the sum over the
        // whole run, and the hash differs from the single-message case.
        let doubled = vec![
            ChatMessage::system("You are a helpful assistant."),
            ChatMessage::system("Always cite your sources."),
            ChatMessage::user("hello"),
        ];
        let two_leading = prefix_fingerprint(&doubled, Some(&tools));
        assert_eq!(
            two_leading.system_chars,
            "You are a helpful assistant.".chars().count()
                + "Always cite your sources.".chars().count()
        );
        assert_ne!(two_leading.system_sha256, base.system_sha256);

        // Editing the SECOND leading system message moves the system hash
        // and leaves the tools hash unchanged.
        let mut edited_second = doubled.clone();
        edited_second[1].content.push('!');
        let second_changed = prefix_fingerprint(&edited_second, Some(&tools));
        assert_ne!(second_changed.system_sha256, two_leading.system_sha256);
        assert_eq!(second_changed.tools_sha256, two_leading.tools_sha256);

        // A system message placed after the first user message is not part
        // of the prefix: neither hash moves relative to the base.
        let trailing = vec![
            ChatMessage::system("You are a helpful assistant."),
            ChatMessage::user("hello"),
            ChatMessage::system("mid-conversation reminder"),
        ];
        let non_leading = prefix_fingerprint(&trailing, Some(&tools));
        assert_eq!(non_leading.system_chars, base.system_chars);
        assert_eq!(non_leading.system_sha256, base.system_sha256);
        assert_eq!(non_leading.tools_sha256, base.tools_sha256);

        // The JSON-array serialization keeps one message "a\n\nb" distinct
        // from two messages "a", "b": merging with a separator would not.
        let joined = vec![ChatMessage::system("a\n\nb"), ChatMessage::user("hello")];
        let split = vec![
            ChatMessage::system("a"),
            ChatMessage::system("b"),
            ChatMessage::user("hello"),
        ];
        assert_ne!(
            prefix_fingerprint(&joined, Some(&tools)).system_sha256,
            prefix_fingerprint(&split, Some(&tools)).system_sha256
        );
    }

    /// Inserts a second leading system message at index 1, the way a
    /// before-call hook may mutate the request messages.
    struct SystemInjectingHook;

    #[async_trait]
    impl HookHandler for SystemInjectingHook {
        fn name(&self) -> &str {
            "inject-second-system"
        }
        fn priority(&self) -> i32 {
            0
        }
        async fn before_llm_call(
            &self,
            messages: &mut Vec<ChatMessage>,
            _model: &mut String,
        ) -> HookResult<()> {
            messages.insert(1, ChatMessage::system("injected guidance"));
            HookResult::Continue(())
        }
    }

    #[tokio::test]
    async fn before_llm_call_hook_inserting_system_message_moves_system_fingerprint() {
        let tools = vec![test_tool_spec("alpha")];
        let mut messages = vec![
            ChatMessage::system("You are a helpful assistant."),
            ChatMessage::user("hello"),
        ];
        let before = prefix_fingerprint(&messages, Some(&tools));

        let mut runner = HookRunner::new();
        runner.register(Box::new(SystemInjectingHook));
        let mut model = String::from("stub-model");
        let result = runner.run_before_llm_call(&mut messages, &mut model).await;
        assert!(matches!(result, HookResult::Continue(())));

        // The hook inserted a second leading system message, so the runtime
        // prefix the provider sees changed: the system fingerprint must move
        // with it while the tools fingerprint stays put.
        assert_eq!(messages.len(), 3);
        let after = prefix_fingerprint(&messages, Some(&tools));
        assert_ne!(after.system_sha256, before.system_sha256);
        assert_eq!(
            after.system_chars,
            before.system_chars + "injected guidance".chars().count()
        );
        assert_eq!(after.tools_sha256, before.tools_sha256);
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn llm_request_payload_off_still_carries_prefix_fingerprints() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();

        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();

        install_writer("off");
        while rx.try_recv().is_ok() {}

        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let provider = StubProvider;
        let history = vec![
            ChatMessage::system("You are a helpful assistant."),
            ChatMessage::user("hello"),
        ];
        let tools = vec![test_tool_spec("alpha"), test_tool_spec("beta")];
        let expected = prefix_fingerprint(&history, Some(&tools));

        let ctx = TurnCtx {
            turn_id: "trace-prefix-fingerprint-test",
            ..test_ctx(&observer, &pacing)
        };
        let _ = announce_llm_request(
            &ctx,
            &history,
            Some(&tools),
            &provider,
            "stub",
            "stub-model",
            0,
        )
        .await;
        let record = next_llm_request(&mut rx, ctx.turn_id).await;

        let attrs = record
            .get("attributes")
            .expect("llm_request record carries attributes");
        assert!(
            attrs.get("request_messages").is_none(),
            "payload capture stays off: no message content may be recorded"
        );
        assert_eq!(
            attrs.get("system_chars").and_then(|v| v.as_u64()),
            Some(expected.system_chars as u64),
            "system_chars counts the leading system message content"
        );
        let system_sha256 = attrs
            .get("system_sha256")
            .and_then(|v| v.as_str())
            .expect("system_sha256 is present with a leading system message");
        assert_eq!(system_sha256.len(), 16, "hash is truncated to 16 hex chars");
        assert!(
            system_sha256
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "hash is lowercase hex"
        );
        assert_eq!(
            system_sha256,
            expected
                .system_sha256
                .as_deref()
                .expect("helper computes a system hash")
        );
        assert_eq!(
            attrs.get("tools_count").and_then(|v| v.as_u64()),
            Some(expected.tools_count as u64),
            "tools_count counts the requested tool specs"
        );
        let tools_sha256 = attrs
            .get("tools_sha256")
            .and_then(|v| v.as_str())
            .expect("tools_sha256 is present when tools are sent");
        assert_eq!(tools_sha256.len(), 16, "hash is truncated to 16 hex chars");
        assert!(
            tools_sha256
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "hash is lowercase hex"
        );
        assert_eq!(
            tools_sha256,
            expected
                .tools_sha256
                .as_deref()
                .expect("helper computes a tools hash")
        );

        zeroclaw_log::clear_broadcast_hook();
    }
}

#[cfg(test)]
mod streaming_fallback_tests {
    use super::super::context::TurnCtx;
    use super::*;
    use crate::agent::cost::{
        TOOL_LOOP_COST_TRACKING_CONTEXT, TOOL_LOOP_TURN_USAGE, ToolLoopCostTrackingContext,
        TurnUsage,
    };
    use crate::observability::NoopObserver;
    use async_trait::async_trait;
    use axum::{Router, http::StatusCode, routing::post};
    use futures_util::StreamExt;
    use futures_util::stream::BoxStream;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;
    use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
    use zeroclaw_api::model_provider::{
        ModelRefusalError, StreamError, StreamEvent, ToolRoundPolicy,
    };
    use zeroclaw_config::schema::PacingConfig;
    use zeroclaw_goal::{
        accounting::{
            GOAL_OPERATION_ACCOUNTING, GoalAbandonmentSettlement, GoalAccountingFailure,
            GoalOperationAccounting, GoalOperationGuard, GoalOperationRequest,
            GoalOperationSettlement,
        },
        task::{GoalAccountingState, GoalDispatchStart},
    };
    use zeroclaw_providers::compatible::{AuthStyle, OpenAiCompatibleModelProvider};
    use zeroclaw_providers::reliable::ReliableModelProvider;
    use zeroclaw_providers::traits::{StreamOptions, StreamResult, TokenUsage};
    use zeroclaw_providers::{
        ModelProvider, ReliableProviderTerminalFailure, ReliableProviderTerminalFailureKind,
    };

    fn assert_goal_stream_settlement(
        result: anyhow::Result<()>,
        expected_state: GoalAccountingState,
    ) {
        if expected_state == GoalAccountingState::Complete {
            result.expect("complete stream usage must settle successfully");
        } else {
            let failure = result.expect_err("incomplete stream usage must fence further calls");
            let accounting = failure
                .downcast_ref::<GoalAccountingFailure>()
                .expect("stream settlement must return a typed accounting failure");
            assert_eq!(accounting.accounting_state(), expected_state);
            assert!(!accounting.has_pending_operation());
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Ordinary-call fixture mirrors the production seam"
    )]
    async fn call_provider(
        ctx: &TurnCtx<'_>,
        provider: &dyn ModelProvider,
        provider_name: &str,
        model: &str,
        dispatch_model: &str,
        request: ChatRequest<'_>,
        recovery_messages: Option<&[ChatMessage]>,
        streaming: bool,
        policy: ToolRoundPolicy,
        iteration: usize,
        guard_tools: Option<&[ToolSpec]>,
        known_tool_names: &std::collections::HashSet<String>,
    ) -> Result<ProviderCallOutcome> {
        super::call_provider(
            ctx,
            provider,
            provider_name,
            model,
            dispatch_model,
            request,
            recovery_messages,
            streaming,
            policy,
            iteration,
            guard_tools,
            known_tool_names,
            None,
        )
        .await
    }

    struct DispatchGateProvider {
        gate: Arc<tokio::sync::Mutex<()>>,
        calls: AtomicUsize,
    }

    impl Attributable for DispatchGateProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "dispatch-gate-test"
        }
    }

    #[async_trait]
    impl ModelProvider for DispatchGateProvider {
        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> Result<String> {
            unreachable!("the fixture uses structured chat")
        }

        async fn chat(&self, _: ChatRequest<'_>, _: &str, _: Option<f64>) -> Result<ChatResponse> {
            assert!(
                self.gate.try_lock().is_err(),
                "dispatch must hold the gate on entry"
            );
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::future::pending().await
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn goal_dispatch_gate_survives_cooperative_yield_before_provider_poll() {
        for step_timeout_secs in [None, Some(10)] {
            let gate = Arc::new(tokio::sync::Mutex::new(()));
            let start =
                zeroclaw_goal::task::GoalDispatchStart::new(Arc::clone(&gate).lock_owned().await);
            let provider = DispatchGateProvider {
                gate: Arc::clone(&gate),
                calls: AtomicUsize::new(0),
            };
            let observer = NoopObserver;
            let pacing = PacingConfig {
                step_timeout_secs,
                ..Default::default()
            };
            let token = tokio_util::sync::CancellationToken::new();
            let mut ctx = recovery_test_ctx(&observer, &pacing);
            ctx.cancellation_token = Some(&token);
            let messages = [ChatMessage::user("test")];
            let known_tool_names = std::collections::HashSet::new();
            let mut call = Box::pin(super::call_provider(
                &ctx,
                &provider,
                "test-provider",
                "test-model",
                "test-model",
                ChatRequest {
                    messages: &messages,
                    tools: None,
                    thinking_level: None,
                    thinking: None,
                },
                None,
                false,
                ToolRoundPolicy::Batch,
                0,
                None,
                &known_tool_names,
                Some(start),
            ));

            // Exhaust the current task's cooperative budget without yielding.
            // Tokio's select then returns Pending before polling either arm.
            while tokio::task::coop::has_budget_remaining() {
                tokio::task::coop::consume_budget().await;
            }
            assert!(futures_util::poll!(call.as_mut()).is_pending());
            assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
            assert!(
                gate.try_lock().is_err(),
                "the unpolled dispatch must retain the gate"
            );

            tokio::task::yield_now().await;
            assert!(futures_util::poll!(call.as_mut()).is_pending());
            assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
            assert!(
                gate.try_lock().is_ok(),
                "the gate must not cover the response wait"
            );
        }
    }

    fn recovery_test_ctx<'a>(observer: &'a NoopObserver, pacing: &'a PacingConfig) -> TurnCtx<'a> {
        TurnCtx {
            observer,
            provider_name: "test-provider",
            model: "test-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
            temperature: Some(0.0),
            approval: None,
            session_prompt_approval_required: true,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            dispatch_drains_goal_root_stop: false,
            on_delta: None,
            event_tx: None,
            hooks: None,
            dedup_exempt_tools: &[],
            pacing,
            strict_tool_parsing: false,
            channel: None,
            draft_reasoning: StreamReasoningMode::Status,
            turn_id: "test-turn",
            agent_alias: None,
            parent_agent_alias: None,
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        }
    }

    struct AdmissionProvider {
        chat: AtomicUsize,
        stream: AtomicUsize,
    }

    impl Attributable for AdmissionProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            "admission-provider"
        }
    }

    fn admission_usage() -> TokenUsage {
        TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(2),
            cached_input_tokens: None,
            cache_creation_input_tokens: None,
            ..Default::default()
        }
    }

    #[async_trait]
    impl ModelProvider for AdmissionProvider {
        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> Result<String> {
            unreachable!("structured chat is used")
        }
        async fn chat(&self, _: ChatRequest<'_>, _: &str, _: Option<f64>) -> Result<ChatResponse> {
            self.chat.fetch_add(1, Ordering::SeqCst);
            Ok(ChatResponse {
                text: Some("response".into()),
                tool_calls: vec![],
                usage: Some(admission_usage()),
                reasoning_content: None,
            })
        }
        fn supports_streaming(&self) -> bool {
            true
        }
        fn stream_chat(
            &self,
            _: ChatRequest<'_>,
            _: &str,
            _: Option<f64>,
            _: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            self.stream.fetch_add(1, Ordering::SeqCst);
            Box::pin(futures_util::stream::iter(vec![
                Ok(StreamEvent::TextDelta(
                    zeroclaw_api::model_provider::StreamChunk::delta("response"),
                )),
                Ok(StreamEvent::Usage(admission_usage())),
                Ok(StreamEvent::Final),
            ]))
        }
    }

    struct AdmissionSpy {
        forbidden: bool,
        admits: AtomicUsize,
        settles: AtomicUsize,
    }

    #[async_trait]
    impl zeroclaw_goal::accounting::GoalOperationAccounting for AdmissionSpy {
        fn admission_guard(&self) -> Result<zeroclaw_goal::accounting::GoalOperationGuard> {
            assert!(!self.forbidden);
            Ok(zeroclaw_goal::accounting::GoalOperationGuard::new(()))
        }

        async fn begin_dispatch(&self) -> Result<zeroclaw_goal::task::GoalDispatchStart> {
            assert!(!self.forbidden);
            Ok(zeroclaw_goal::task::GoalDispatchStart::new(
                Arc::new(tokio::sync::Mutex::new(())).lock_owned().await,
            ))
        }

        async fn release_unstarted(&self) -> Result<()> {
            panic!("a stopped call must not admit; a live call must dispatch")
        }

        async fn admit(
            &self,
            request: zeroclaw_goal::accounting::GoalOperationRequest,
        ) -> Result<()> {
            assert!(!self.forbidden, "unexpected accountant admission");
            assert_eq!(request.model_provider, "test-provider");
            assert_eq!(request.model, "test-model");
            self.admits.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn settle(
            &self,
            _: zeroclaw_goal::accounting::GoalOperationSettlement,
        ) -> Result<()> {
            self.settles.fetch_add(1, Ordering::SeqCst);
            panic!("call_provider must not settle")
        }
        async fn pricing_complete(&self) -> Result<bool> {
            Ok(true)
        }
    }

    async fn admission_call(
        provider: &AdmissionProvider,
        streaming: bool,
    ) -> Result<ProviderCallOutcome> {
        ensure_goal_foreground_active()?;
        let _admission =
            crate::agent::cost::admit_goal_operation_if_scoped("test-provider", "test-model")
                .await?;
        let dispatch_start = crate::agent::cost::begin_goal_dispatch_if_scoped().await?;
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let ctx = recovery_test_ctx(&observer, &pacing);
        let messages = [ChatMessage::user("hello")];
        super::call_provider(
            &ctx,
            provider,
            "test-provider",
            "test-model",
            "test-model",
            ChatRequest {
                messages: &messages,
                tools: None,
                thinking_level: None,
                thinking: None,
            },
            None,
            streaming,
            ToolRoundPolicy::Batch,
            0,
            None,
            &std::collections::HashSet::new(),
            dispatch_start,
        )
        .await
    }

    #[tokio::test]
    async fn goal_settlement_provider_admission_rejects_stopped_or_expired_root() {
        for streaming in [false, true] {
            for cancelled in [false, true] {
                let directory = tempfile::TempDir::new().unwrap();
                let handle =
                    crate::control_plane::ControlPlaneHandle::open(directory.path()).unwrap();
                let token = tokio_util::sync::CancellationToken::new();
                let now = tokio::time::Instant::now();
                let deadline = if cancelled {
                    now + Duration::from_secs(60)
                } else {
                    now
                };
                if cancelled {
                    token.cancel();
                }
                let root = crate::goal_accounting::GoalForegroundContext::new_root(
                    zeroclaw_goal::GoalExecutionScope::new(
                        "goal-accounting",
                        "matrix_goal-accounting",
                        1,
                    )
                    .unwrap(),
                    handle,
                    token,
                    Some(deadline),
                );
                let provider = AdmissionProvider {
                    chat: AtomicUsize::new(0),
                    stream: AtomicUsize::new(0),
                };
                let spy = Arc::new(AdmissionSpy {
                    forbidden: true,
                    admits: AtomicUsize::new(0),
                    settles: AtomicUsize::new(0),
                });
                let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
                    spy.clone();
                let result = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                    .scope(
                        Some(accountant),
                        root.scope(admission_call(&provider, streaming)),
                    )
                    .await;
                let error = match result {
                    Err(error) => error,
                    Ok(_) => panic!("stopped Goal was admitted"),
                };
                assert!(error.downcast_ref::<ToolLoopCancelled>().is_some());
                assert_eq!(provider.chat.load(Ordering::SeqCst), 0);
                assert_eq!(provider.stream.load(Ordering::SeqCst), 0);
                assert_eq!(spy.admits.load(Ordering::SeqCst), 0);
                assert_eq!(spy.settles.load(Ordering::SeqCst), 0);
            }
        }
    }

    #[tokio::test]
    async fn goal_settlement_provider_admission_live_and_unscoped_succeed() {
        for streaming in [false, true] {
            for scoped in [false, true] {
                let directory = tempfile::TempDir::new().unwrap();
                let handle =
                    crate::control_plane::ControlPlaneHandle::open(directory.path()).unwrap();
                let root = crate::goal_accounting::GoalForegroundContext::new_root(
                    zeroclaw_goal::GoalExecutionScope::new(
                        "goal-accounting",
                        "matrix_goal-accounting",
                        1,
                    )
                    .unwrap(),
                    handle,
                    tokio_util::sync::CancellationToken::new(),
                    Some(tokio::time::Instant::now() + Duration::from_secs(60)),
                );
                let provider = AdmissionProvider {
                    chat: AtomicUsize::new(0),
                    stream: AtomicUsize::new(0),
                };
                let spy = Arc::new(AdmissionSpy {
                    forbidden: false,
                    admits: AtomicUsize::new(0),
                    settles: AtomicUsize::new(0),
                });
                let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
                    spy.clone();
                let outcome = if scoped {
                    zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                        .scope(
                            Some(accountant),
                            root.scope(admission_call(&provider, streaming)),
                        )
                        .await
                } else {
                    admission_call(&provider, streaming).await
                }
                .unwrap();
                assert!(outcome.chat_result.is_ok());
                assert_eq!(
                    provider.chat.load(Ordering::SeqCst),
                    usize::from(!streaming)
                );
                assert_eq!(
                    provider.stream.load(Ordering::SeqCst),
                    usize::from(streaming)
                );
                assert_eq!(spy.admits.load(Ordering::SeqCst), usize::from(scoped));
                assert_eq!(spy.settles.load(Ordering::SeqCst), 0);
                assert_eq!(outcome.attempts.len(), 1);
                let attempt = &outcome.attempts[0];
                assert_eq!(
                    attempt.provider_ref(),
                    if streaming {
                        "admission-provider"
                    } else {
                        "test-provider"
                    }
                );
                assert_eq!(attempt.model(), "test-model");
                match attempt.outcome() {
                    zeroclaw_providers::dispatch::AttemptUsageOutcome::Complete(usage) => {
                        assert_eq!(usage.input_tokens, Some(10));
                        assert_eq!(usage.output_tokens, Some(2));
                    }
                    other => panic!("unexpected attempt outcome: {other:?}"),
                }
            }
        }
    }
    struct NativeLevelRecoveryProvider {
        requests: std::sync::Mutex<
            Vec<(
                Option<zeroclaw_api::model_provider::ThinkingLevel>,
                Option<u32>,
            )>,
        >,
        reject_image: bool,
    }
    impl Attributable for NativeLevelRecoveryProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            "native-level-recovery"
        }
    }
    impl NativeLevelRecoveryProvider {
        fn record(&self, request: ChatRequest<'_>) {
            self.requests.lock().unwrap().push((
                request.thinking_level,
                request.thinking.map(|thinking| thinking.budget_tokens),
            ));
        }
    }
    #[async_trait]
    impl ModelProvider for NativeLevelRecoveryProvider {
        async fn chat_with_system(
            &self,
            _system: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            anyhow::bail!("recovery must use ChatRequest")
        }
        fn supports_exact_request_replay(&self, _request: ChatRequest<'_>, _model: &str) -> bool {
            true
        }
        fn supports_streaming(&self) -> bool {
            true
        }
        fn stream_chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            self.record(request);
            let event = if self.reject_image {
                Err(StreamError::HttpStatus {
                    status: 400,
                    message: "image request rejected".into(),
                })
            } else {
                Ok(StreamEvent::Final)
            };
            Box::pin(futures_util::stream::iter([event]))
        }
        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            self.record(request);
            if self.reject_image
                && request
                    .messages
                    .iter()
                    .any(|message| message.content.contains("[IMAGE:"))
            {
                return Err(StreamError::HttpStatus {
                    status: 400,
                    message: "rejected request".into(),
                }
                .into());
            }
            Ok(ChatResponse {
                text: Some("recovered native context".into()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    #[tokio::test]
    async fn native_thinking_request_survives_stream_and_image_reconstruction_over_ambient_scope() {
        use zeroclaw_api::model_provider::{NativeThinkingParams, ThinkingLevel};
        for (streaming, image_rejection) in [(true, false), (false, true), (true, true)] {
            let provider = NativeLevelRecoveryProvider {
                requests: Default::default(),
                reject_image: image_rejection,
            };
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let ctx = recovery_test_ctx(&observer, &pacing);
            let original = [ChatMessage::user("[IMAGE:data:image/png;base64,aGVsbG8=]")];
            let recovery = [ChatMessage::user("image omitted")];
            let outcome = zeroclaw_api::NATIVE_THINKING_LEVEL
                .scope(
                    Some(ThinkingLevel::High),
                    call_provider(
                        &ctx,
                        &provider,
                        "test-provider",
                        "test-model",
                        "test-model",
                        ChatRequest {
                            messages: &original,
                            tools: None,
                            thinking: Some(NativeThinkingParams {
                                budget_tokens: 2_048,
                                display: None,
                            }),
                            thinking_level: Some(ThinkingLevel::Low),
                        },
                        image_rejection.then_some(recovery.as_slice()),
                        streaming,
                        ToolRoundPolicy::Batch,
                        0,
                        None,
                        &std::collections::HashSet::new(),
                    ),
                )
                .await
                .unwrap();
            assert_eq!(
                outcome.chat_result.unwrap().text.as_deref(),
                Some("recovered native context")
            );
            assert_eq!(outcome.image_recovery_succeeded, image_rejection);
            let requests = provider.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert!(
                requests
                    .iter()
                    .all(|request| *request == (Some(ThinkingLevel::Low), Some(2_048)))
            );
        }
    }

    struct RejectedImageThenPendingProvider {
        calls: AtomicUsize,
        recovery_started: tokio::sync::Notify,
    }

    impl Attributable for RejectedImageThenPendingProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            "pending-image-recovery"
        }
    }

    #[async_trait]
    impl ModelProvider for RejectedImageThenPendingProvider {
        fn supports_exact_request_replay(&self, _request: ChatRequest<'_>, _model: &str) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            unreachable!("structured chat is used")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_secs(4)).await;
                return Err(StreamError::HttpStatus {
                    status: 400,
                    message: "rejected request".into(),
                }
                .into());
            }
            self.recovery_started.notify_one();
            std::future::pending().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn image_recovery_obeys_turn_cancellation() {
        for step_timeout_secs in [None, Some(10)] {
            let provider = RejectedImageThenPendingProvider {
                calls: AtomicUsize::new(0),
                recovery_started: tokio::sync::Notify::new(),
            };
            let observer = NoopObserver;
            let pacing = PacingConfig {
                step_timeout_secs,
                ..Default::default()
            };
            let token = tokio_util::sync::CancellationToken::new();
            let mut ctx = recovery_test_ctx(&observer, &pacing);
            ctx.cancellation_token = Some(&token);
            let original = [ChatMessage::user("[IMAGE:data:image/png;base64,aGVsbG8=]")];
            let recovery = [ChatMessage::user("image omitted")];
            let known_tool_names = std::collections::HashSet::new();
            let call = call_provider(
                &ctx,
                &provider,
                "test-provider",
                "test-model",
                "test-model",
                ChatRequest {
                    messages: &original,
                    tools: None,
                    thinking_level: zeroclaw_api::current_native_thinking_level(),
                    thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                        .try_with(Clone::clone)
                        .ok()
                        .flatten(),
                },
                Some(&recovery),
                false,
                zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                0,
                None,
                &known_tool_names,
            );
            let cancel = async {
                provider.recovery_started.notified().await;
                token.cancel();
            };
            let (outcome, ()) = tokio::time::timeout(Duration::from_secs(11), async {
                tokio::join!(call, cancel)
            })
            .await
            .expect("cancellation must terminate a pending recovery");
            let outcome = outcome.unwrap();
            assert!(is_tool_loop_cancelled(&outcome.chat_result.unwrap_err()));
            assert!(!outcome.image_recovery_succeeded);
            assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn image_recovery_keeps_original_step_deadline() {
        let provider = RejectedImageThenPendingProvider {
            calls: AtomicUsize::new(0),
            recovery_started: tokio::sync::Notify::new(),
        };
        let observer = NoopObserver;
        let pacing = PacingConfig {
            step_timeout_secs: Some(10),
            ..Default::default()
        };
        let ctx = recovery_test_ctx(&observer, &pacing);
        let original = [ChatMessage::user("[IMAGE:data:image/png;base64,aGVsbG8=]")];
        let recovery = [ChatMessage::user("image omitted")];
        let started = tokio::time::Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_secs(11),
            call_provider(
                &ctx,
                &provider,
                "test-provider",
                "test-model",
                "test-model",
                ChatRequest {
                    messages: &original,
                    tools: None,
                    thinking_level: zeroclaw_api::current_native_thinking_level(),
                    thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                        .try_with(Clone::clone)
                        .ok()
                        .flatten(),
                },
                Some(&recovery),
                false,
                zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                0,
                None,
                &std::collections::HashSet::new(),
            ),
        )
        .await
        .expect("recovery must not receive a fresh ten-second allowance")
        .unwrap();
        assert!(
            outcome
                .chat_result
                .unwrap_err()
                .to_string()
                .contains("step_timeout_secs")
        );
        assert_eq!(started.elapsed(), Duration::from_secs(10));
        assert!(!outcome.image_recovery_succeeded);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    }

    struct EmptyStreamThenTextProvider {
        stream_calls: Arc<AtomicUsize>,
        non_stream_calls: Arc<AtomicUsize>,
        cancel_on_final: Option<tokio_util::sync::CancellationToken>,
        policies: Arc<std::sync::Mutex<Vec<ToolRoundPolicy>>>,
    }

    struct PreExecutedToolThenEmptyProvider {
        non_stream_calls: AtomicUsize,
    }

    struct EmptyThenPendingProvider {
        calls: AtomicUsize,
        retry_started: Arc<tokio::sync::Notify>,
    }

    struct StreamRefusalProvider {
        stream_calls: std::sync::Arc<AtomicUsize>,
        non_stream_calls: std::sync::Arc<AtomicUsize>,
    }

    struct RefusalRescueProvider {
        non_stream_calls: std::sync::Arc<AtomicUsize>,
    }

    struct StreamFailureNoReplayProvider {
        non_stream_calls: Arc<AtomicUsize>,
    }

    struct VisibleThenServerStreamFailureProvider {
        non_stream_calls: Arc<AtomicUsize>,
    }

    impl Attributable for EmptyStreamThenTextProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "EmptyStreamThenTextProvider"
        }
    }

    impl Attributable for PreExecutedToolThenEmptyProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "PreExecutedToolThenEmptyProvider"
        }
    }

    impl Attributable for EmptyThenPendingProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "EmptyThenPendingProvider"
        }
    }

    impl Attributable for StreamRefusalProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "StreamRefusalProvider"
        }
    }

    impl Attributable for RefusalRescueProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "RefusalRescueProvider"
        }
    }

    impl Attributable for StreamFailureNoReplayProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "StreamFailureNoReplayProvider"
        }
    }

    impl Attributable for VisibleThenServerStreamFailureProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "VisibleThenServerStreamFailureProvider"
        }
    }

    #[async_trait]
    impl ModelProvider for EmptyStreamThenTextProvider {
        async fn chat_with_tool_round_policy(
            &self,
            request: ChatRequest<'_>,
            model: &str,
            temperature: Option<f64>,
            policy: ToolRoundPolicy,
        ) -> Result<ChatResponse> {
            self.policies.lock().unwrap().push(policy);
            self.chat(request, model, temperature).await
        }

        fn stream_chat_with_tool_round_policy(
            &self,
            request: ChatRequest<'_>,
            model: &str,
            temperature: Option<f64>,
            options: StreamOptions,
            policy: ToolRoundPolicy,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            self.policies.lock().unwrap().push(policy);
            self.stream_chat(request, model, temperature, options)
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            self.non_stream_calls.fetch_add(1, Ordering::Relaxed);
            Ok(ChatResponse {
                text: Some("fallback response".to_string()),
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    input_tokens: Some(20),
                    output_tokens: Some(7),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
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
            _options: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            self.stream_calls.fetch_add(1, Ordering::Relaxed);
            let cancel_on_final = self.cancel_on_final.clone();
            Box::pin(
                futures_util::stream::iter(vec![
                    Ok(StreamEvent::Usage(TokenUsage {
                        input_tokens: Some(10),
                        output_tokens: Some(5),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        ..Default::default()
                    })),
                    Ok(StreamEvent::TextDelta(
                        zeroclaw_api::model_provider::StreamChunk::reasoning("private reasoning"),
                    )),
                    Ok(StreamEvent::Final),
                ])
                .inspect(move |event| {
                    if matches!(event, Ok(StreamEvent::Final))
                        && let Some(token) = &cancel_on_final
                    {
                        token.cancel();
                    }
                }),
            )
        }
    }

    #[async_trait]
    impl ModelProvider for PreExecutedToolThenEmptyProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            self.non_stream_calls.fetch_add(1, Ordering::Relaxed);
            Ok(ChatResponse {
                text: Some("must not be requested".to_string()),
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
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            Box::pin(futures_util::stream::iter(vec![
                Ok(StreamEvent::PreExecutedToolCall {
                    name: "provider_tool".to_string(),
                    args: "{}".to_string(),
                }),
                Ok(StreamEvent::PreExecutedToolResult {
                    name: "provider_tool".to_string(),
                    output: "completed".to_string(),
                }),
                Ok(StreamEvent::Final),
            ]))
        }
    }

    #[async_trait]
    impl ModelProvider for EmptyThenPendingProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
                return Ok(ChatResponse {
                    text: None,
                    tool_calls: Vec::new(),
                    usage: Some(TokenUsage {
                        input_tokens: Some(10),
                        output_tokens: Some(5),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        ..Default::default()
                    }),
                    reasoning_content: None,
                });
            }
            self.retry_started.notify_one();
            std::future::pending::<Result<ChatResponse>>().await
        }
    }

    #[async_trait]
    impl ModelProvider for StreamRefusalProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            self.non_stream_calls.fetch_add(1, Ordering::Relaxed);
            Ok("must not replay".to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            self.non_stream_calls.fetch_add(1, Ordering::Relaxed);
            Ok(ChatResponse {
                text: Some("must not replay".to_string()),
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
            _request: ChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            self.stream_calls.fetch_add(1, Ordering::Relaxed);
            Box::pin(futures_util::stream::iter(vec![Err(
                StreamError::ModelRefusal(Box::new(ModelRefusalError {
                    requested_model: model.to_string(),
                    category: Some("private-safety-category".to_string()),
                    usage: Some(Box::new(TokenUsage {
                        input_tokens: Some(7),
                        output_tokens: Some(3),
                        cached_input_tokens: Some(1),
                        cache_creation_input_tokens: None,
                        ..Default::default()
                    })),
                    attempted_candidate: None,
                    attempted_candidate_index: None,
                })),
            )]))
        }
    }

    #[async_trait]
    impl ModelProvider for RefusalRescueProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            Ok("rescued".to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            self.non_stream_calls.fetch_add(1, Ordering::Relaxed);
            Ok(ChatResponse {
                text: Some("rescued".to_string()),
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    input_tokens: Some(11),
                    output_tokens: Some(4),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
            })
        }
    }

    #[async_trait]
    impl ModelProvider for StreamFailureNoReplayProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            self.non_stream_calls.fetch_add(1, Ordering::Relaxed);
            Ok(ChatResponse {
                text: Some("must not replay".to_string()),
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
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            Box::pin(futures_util::stream::iter(vec![Err(
                zeroclaw_providers::traits::StreamError::ModelProvider(
                    "error sending request for url (http://127.0.0.1:9/v1/messages): \
                     client error (Connect): connection refused"
                        .to_string(),
                ),
            )]))
        }
    }

    #[async_trait]
    impl ModelProvider for VisibleThenServerStreamFailureProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            self.non_stream_calls.fetch_add(1, Ordering::Relaxed);
            Ok(ChatResponse {
                text: Some("must not replay".to_string()),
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
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            Box::pin(futures_util::stream::iter(vec![
                Ok(StreamEvent::TextDelta(
                    zeroclaw_api::model_provider::StreamChunk::delta("visible"),
                )),
                Err(zeroclaw_providers::traits::StreamError::ModelProvider(
                    "503 Service Unavailable".to_string(),
                )),
            ]))
        }
    }

    #[tokio::test]
    async fn completed_empty_stream_uses_one_non_streaming_fallback() {
        for policy in [ToolRoundPolicy::Batch, ToolRoundPolicy::Single] {
            check_empty_stream_recovery(false, policy).await;
        }
    }

    #[tokio::test]
    async fn cancelled_empty_stream_does_not_start_recovery() {
        check_empty_stream_recovery(true, ToolRoundPolicy::Batch).await;
    }

    async fn check_empty_stream_recovery(cancel_on_final: bool, policy: ToolRoundPolicy) {
        let stream_calls = Arc::new(AtomicUsize::new(0));
        let non_stream_calls = Arc::new(AtomicUsize::new(0));
        let policies = Arc::new(std::sync::Mutex::new(Vec::new()));
        let token = tokio_util::sync::CancellationToken::new();
        let provider = EmptyStreamThenTextProvider {
            stream_calls: Arc::clone(&stream_calls),
            non_stream_calls: Arc::clone(&non_stream_calls),
            cancel_on_final: cancel_on_final.then(|| token.clone()),
            policies: Arc::clone(&policies),
        };
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".to_string(),
                Box::new(provider) as Box<dyn ModelProvider>,
            )],
            1,
            1,
        );
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let cost_context = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = std::sync::Arc::new(parking_lot::Mutex::new(TurnUsage::default()));
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);
        let ctx = TurnCtx {
            observer: &observer,
            provider_name: "test-provider",
            model: "test-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
            temperature: Some(0.0),
            approval: None,
            session_prompt_approval_required: true,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: Some(&token),
            dispatch_drains_goal_root_stop: false,
            on_delta: None,
            event_tx: Some(&event_tx),
            hooks: None,
            dedup_exempt_tools: &[],
            pacing: &pacing,
            strict_tool_parsing: false,
            channel: None,
            draft_reasoning: StreamReasoningMode::Status,
            turn_id: "test-turn",
            agent_alias: None,
            parent_agent_alias: None,
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        };

        let outcome = TOOL_LOOP_TURN_USAGE
            .scope(
                Some(std::sync::Arc::clone(&turn_usage)),
                TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                    Some(cost_context),
                    call_provider(
                        &ctx,
                        &provider,
                        "test-provider",
                        "test-model",
                        "test-model",
                        ChatRequest {
                            messages: &[ChatMessage::user("go")],
                            tools: None,
                            thinking_level: zeroclaw_api::current_native_thinking_level(),
                            thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                                .try_with(Clone::clone)
                                .ok()
                                .flatten(),
                        },
                        None,
                        true,
                        policy,
                        0,
                        None,
                        &std::collections::HashSet::new(),
                    ),
                ),
            )
            .await
            .expect("provider call returns its terminal outcome");

        assert_eq!(stream_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            *policies.lock().unwrap(),
            vec![policy; if cancel_on_final { 1 } else { 2 }],
            "non-stream recovery must preserve the stream request's explicit policy"
        );
        assert!(matches!(
            event_rx
                .try_recv()
                .expect("reasoning event must be forwarded once"),
            zeroclaw_api::agent::TurnEvent::Thinking { delta }
                if delta == "private reasoning"
        ));
        assert!(
            event_rx.try_recv().is_err(),
            "reasoning must be forwarded once"
        );
        let recorded = *turn_usage.lock();
        assert_eq!(recorded.input_tokens, 0);
        assert_eq!(recorded.output_tokens, 0);
        assert_eq!(outcome.attempts[0].provider_ref(), "primary");
        assert!(matches!(
            outcome.attempts[0].outcome(),
            zeroclaw_providers::dispatch::AttemptUsageOutcome::OutcomeUnknown {
                observed: Some(usage),
            } if usage.input_tokens == Some(10) && usage.output_tokens == Some(5)
        ));
        if cancel_on_final {
            assert!(outcome.chat_result.unwrap_err().is::<ToolLoopCancelled>());
            assert_eq!(non_stream_calls.load(Ordering::Relaxed), 0);
            assert_eq!(outcome.attempts.len(), 1);
            return;
        }
        let response = outcome.chat_result.expect("fallback response succeeds");
        assert_eq!(response.text.as_deref(), Some("fallback response"));
        assert_eq!(non_stream_calls.load(Ordering::Relaxed), 1);
        assert_eq!(outcome.attempts.len(), 2);
        assert_eq!(outcome.attempts[1].provider_ref(), "primary");
        assert!(matches!(
            outcome.attempts[1].outcome(),
            zeroclaw_providers::dispatch::AttemptUsageOutcome::Complete(usage)
                if usage.input_tokens == Some(20) && usage.output_tokens == Some(7)
        ));
    }

    #[tokio::test]
    async fn stream_failure_without_fallback_recovers_via_non_streaming() {
        let non_stream_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".to_string(),
                Box::new(StreamFailureNoReplayProvider {
                    non_stream_calls: Arc::clone(&non_stream_calls),
                }) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let ctx = TurnCtx {
            observer: &observer,
            provider_name: "test-provider",
            model: "test-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
            temperature: Some(0.0),
            approval: None,
            session_prompt_approval_required: true,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            dispatch_drains_goal_root_stop: false,
            on_delta: None,
            event_tx: None,
            hooks: None,
            dedup_exempt_tools: &[],
            pacing: &pacing,
            strict_tool_parsing: false,
            channel: None,
            draft_reasoning: StreamReasoningMode::Status,
            turn_id: "test-turn",
            agent_alias: None,
            parent_agent_alias: None,
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        };

        let outcome = call_provider(
            &ctx,
            &provider,
            "test-provider",
            "test-model",
            "test-model",
            ChatRequest {
                messages: &[ChatMessage::user("go")],
                tools: None,
                thinking_level: zeroclaw_api::current_native_thinking_level(),
                thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                    .try_with(Clone::clone)
                    .ok()
                    .flatten(),
            },
            None,
            true,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
            0,
            None,
            &std::collections::HashSet::new(),
        )
        .await
        .expect("stream fallback remains a provider-call outcome");

        let response = outcome.chat_result.expect("fallback response succeeds");
        assert_eq!(response.text.as_deref(), Some("must not replay"));
        assert_eq!(non_stream_calls.load(Ordering::Relaxed), 1);
        assert_eq!(outcome.attempts.len(), 2);
    }

    #[tokio::test]
    async fn visible_stream_failure_after_tool_work_asks_for_verification() {
        let non_stream_calls = Arc::new(AtomicUsize::new(0));
        let provider = VisibleThenServerStreamFailureProvider {
            non_stream_calls: Arc::clone(&non_stream_calls),
        };
        for history in [
            ChatMessage::tool("done"),
            ChatMessage::user("  [Tool results]\nwrite: done"),
            ChatMessage::assistant(ChatMessage::pruned_tool_exchange_summary(1)),
        ] {
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let error = crate::agent::turn::stream_consume::consume_provider_streaming_response(
                &provider,
                &[ChatMessage::user("go"), history],
                None,
                &std::collections::HashSet::new(),
                "test-model",
                None,
                None,
                None,
                Some(&tx),
                false,
                StreamReasoningMode::Status,
                None,
            )
            .await
            .expect_err("interruption after visible output");
            assert!(
                matches!(rx.recv().await, Some(zeroclaw_api::agent::TurnEvent::Chunk { delta }) if delta == "visible")
            );
            let guidance = crate::agent::terminal_completion_error_message(&error, None);
            assert_eq!(
                guidance,
                Some(crate::i18n::get_required_cli_string(
                    "turn-interrupted-verify-work"
                ))
            );
        }
        assert_eq!(non_stream_calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn visible_stream_failure_preserves_partial_text_and_typed_server_cause_without_replay() {
        let non_stream_calls = Arc::new(AtomicUsize::new(0));
        let provider = VisibleThenServerStreamFailureProvider {
            non_stream_calls: Arc::clone(&non_stream_calls),
        };
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);
        let ctx = TurnCtx {
            observer: &observer,
            provider_name: "test-provider",
            model: "test-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
            temperature: Some(0.0),
            approval: None,
            session_prompt_approval_required: true,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            dispatch_drains_goal_root_stop: false,
            on_delta: None,
            event_tx: Some(&event_tx),
            hooks: None,
            dedup_exempt_tools: &[],
            pacing: &pacing,
            strict_tool_parsing: false,
            channel: None,
            draft_reasoning: StreamReasoningMode::Status,
            turn_id: "test-turn",
            agent_alias: None,
            parent_agent_alias: None,
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        };

        let error = call_provider(
            &ctx,
            &provider,
            "test-provider",
            "test-model",
            "test-model",
            ChatRequest {
                messages: &[ChatMessage::user("go")],
                tools: None,
                thinking_level: zeroclaw_api::current_native_thinking_level(),
                thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                    .try_with(Clone::clone)
                    .ok()
                    .flatten(),
            },
            None,
            true,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
            0,
            None,
            &std::collections::HashSet::new(),
        )
        .await
        .expect("stream interruption remains a provider-call outcome")
        .chat_result
        .expect_err("visible stream failure must remain terminal");

        match event_rx
            .recv()
            .await
            .expect("visible chunk must be delivered")
        {
            zeroclaw_api::agent::TurnEvent::Chunk { delta } => assert_eq!(delta, "visible"),
            other => panic!("expected visible chunk, got {other:?}"),
        }
        let interrupted = error
            .downcast_ref::<StreamInterruptedAfterOutput>()
            .expect("visible output must preserve its typed interruption outcome");
        assert_eq!(interrupted.partial_text, "visible");
        assert_eq!(
            interrupted.to_string(),
            "model_provider stream error: ModelProvider error: 503 Service Unavailable"
        );

        let terminal = error
            .chain()
            .find_map(|source| source.downcast_ref::<ReliableProviderTerminalFailure>())
            .expect("stream interruption must expose its typed provider cause");
        assert_eq!(
            terminal.kind(),
            ReliableProviderTerminalFailureKind::ProviderServer
        );
        assert_eq!(
            crate::agent::terminal_completion_error_message(&error, None),
            Some(crate::i18n::get_required_cli_string(
                "turn-interrupted-continue-text"
            ))
        );
        assert_eq!(non_stream_calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn compatible_stream_failures_recover_to_typed_terminal_kinds_without_replay() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let cases = [
            (
                StatusCode::UNAUTHORIZED,
                ReliableProviderTerminalFailureKind::Authentication,
            ),
            (
                StatusCode::NOT_FOUND,
                ReliableProviderTerminalFailureKind::ModelNotFound,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                ReliableProviderTerminalFailureKind::RateLimited,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                ReliableProviderTerminalFailureKind::ProviderServer,
            ),
        ];

        for (status, expected_kind) in cases {
            let request_count = Arc::new(AtomicUsize::new(0));
            let request_count_for_route = Arc::clone(&request_count);
            let app = Router::new().route(
                "/chat/completions",
                post(move || {
                    let request_count = Arc::clone(&request_count_for_route);
                    async move {
                        request_count.fetch_add(1, Ordering::Relaxed);
                        (status, "upstream failure")
                    }
                }),
            );
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind compatible test server");
            let addr = listener.local_addr().expect("read compatible test address");
            let server = ::zeroclaw_spawn::spawn!(async move {
                axum::serve(listener, app)
                    .await
                    .expect("serve compatible test response");
            });
            let compatible = OpenAiCompatibleModelProvider::builder("test")
                .display_name("Test Compatible")
                .base_url(&format!("http://{addr}"))
                .credential(None)
                .auth_style(AuthStyle::Bearer)
                .build();
            let provider = ReliableModelProvider::new(
                "test",
                vec![(
                    "primary".to_string(),
                    Box::new(compatible) as Box<dyn ModelProvider>,
                )],
                0,
                1,
            );
            let ctx = TurnCtx {
                observer: &observer,
                provider_name: "test-provider",
                model: "test-model",
                context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
                temperature: Some(0.0),
                approval: None,
                session_prompt_approval_required: true,
                channel_name: "test",
                channel_reply_target: None,
                cancellation_token: None,
                dispatch_drains_goal_root_stop: false,
                on_delta: None,
                event_tx: None,
                hooks: None,
                dedup_exempt_tools: &[],
                pacing: &pacing,
                strict_tool_parsing: false,
                channel: None,
                draft_reasoning: StreamReasoningMode::Status,
                turn_id: "test-turn",
                agent_alias: None,
                parent_agent_alias: None,
                serving_provider_name: None,
                serving_model: None,
                channel_alias: None,
                channel_thread_ts: None,
            };

            let outcome = call_provider(
                &ctx,
                &provider,
                "test-provider",
                "test-model",
                "test-model",
                ChatRequest {
                    messages: &[ChatMessage::user("go")],
                    tools: None,
                    thinking_level: zeroclaw_api::current_native_thinking_level(),
                    thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                        .try_with(Clone::clone)
                        .ok()
                        .flatten(),
                },
                None,
                true,
                zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                0,
                None,
                &std::collections::HashSet::new(),
            )
            .await
            .expect("stream failure is returned as a provider-call outcome");
            let error = outcome
                .chat_result
                .expect_err("the compatible stream failure must remain terminal");
            let terminal = error
                .chain()
                .find_map(|source| source.downcast_ref::<ReliableProviderTerminalFailure>())
                .expect("recovery error must preserve a typed terminal cause");

            assert_eq!(
                terminal.kind(),
                expected_kind,
                "{status} must retain its compatible streaming classification"
            );
            // With the fix, both stream and non-stream attempts are made
            assert_eq!(request_count.load(Ordering::Relaxed), 2, "{status}");
            assert_eq!(outcome.attempts.len(), 2);
            server.abort();
        }
    }

    #[tokio::test]
    async fn factory_exact_replay_image_recovery_is_one_image_free_request() {
        use axum::Json;
        use axum::response::IntoResponse;

        let request_count = Arc::new(AtomicUsize::new(0));
        let request_count_for_route = Arc::clone(&request_count);
        let app = Router::new().route(
            "/chat/completions",
            post(move |Json(body): Json<serde_json::Value>| {
                let request_count = Arc::clone(&request_count_for_route);
                async move {
                    let attempt = request_count.fetch_add(1, Ordering::Relaxed);
                    let has_image = body["messages"].as_array().unwrap().iter().any(|message| {
                        message["content"].as_array().is_some_and(|parts| {
                            parts.iter().any(|part| part["type"] == "image_url")
                        })
                    });
                    assert_eq!(
                        has_image,
                        attempt == 0,
                        "only the original request carries images"
                    );
                    assert_eq!(body["model"], "test-model");
                    if attempt == 0 {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({
                                "error": {"message": "image-bearing request rejected"}
                            })),
                        )
                            .into_response();
                    }
                    Json(serde_json::json!({
                        "choices": [{"message": {"content": "recovered"}}]
                    }))
                    .into_response()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind compatible recovery server");
        let addr = listener.local_addr().expect("read recovery server address");
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("serve compatible recovery responses");
        });
        let original = [ChatMessage::user(
            "inspect [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC]",
        )];
        let recovery = [ChatMessage::user("inspect")];
        let provider = zeroclaw_providers::create_resilient_model_provider_with_options(
            "custom",
            None,
            Some(&format!("http://{addr}")),
            &zeroclaw_config::schema::ReliabilityConfig {
                provider_retries: 0,
                provider_backoff_ms: 1,
                ..Default::default()
            },
            &zeroclaw_providers::ModelProviderRuntimeOptions::default(),
        )
        .expect("construct production factory and reliability wrappers");
        let provider = zeroclaw_providers::router::RouterModelProvider::new(
            "test-router",
            vec![
                (
                    "default".into(),
                    Box::new(StreamFailureNoReplayProvider {
                        non_stream_calls: Arc::new(AtomicUsize::new(0)),
                    }),
                ),
                ("test-provider".into(), provider),
            ],
            vec![(
                "images".into(),
                zeroclaw_providers::router::Route {
                    provider_name: "test-provider".into(),
                    model: "test-model".into(),
                },
            )],
            "default-model".into(),
        );
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let ctx = recovery_test_ctx(&observer, &pacing);

        let outcome = call_provider(
            &ctx,
            &provider,
            "test-provider",
            "test-model",
            "hint:images",
            ChatRequest {
                messages: &original,
                tools: None,
                thinking_level: zeroclaw_api::current_native_thinking_level(),
                thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                    .try_with(Clone::clone)
                    .ok()
                    .flatten(),
            },
            Some(&recovery),
            false,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
            0,
            None,
            &std::collections::HashSet::new(),
        )
        .await
        .expect("provider call returns its outcome");

        assert_eq!(
            outcome.chat_result.unwrap().text.as_deref(),
            Some("recovered")
        );
        assert!(outcome.image_recovery_succeeded);
        assert_eq!(outcome.attempts.len(), 2);
        assert_eq!(
            request_count.load(Ordering::Relaxed),
            2,
            "recovery must add exactly one physical request"
        );
        server.abort();
    }

    const LIMIT_OPEN: &str = concat!(
        "event: message_start\ndata: ",
        r#"{"type":"message_start","message":{"id":"m","role":"assistant","content":[],"usage":"#,
        r#"{"input_tokens":6,"cache_read_input_tokens":4,"cache_creation_input_tokens":2,"output_tokens":1}}}"#,
        "\n\n",
    );
    const LIMIT_TAIL: &str = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":3}}\n\n";
    const LIMIT_CLOSE: &str = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    async fn native_limit_provider(
        before_limit: &'static str,
        after_limit: &'static str,
        stop: &'static str,
        json_limit_text: Option<&'static str>,
    ) -> (
        zeroclaw_providers::anthropic::AnthropicModelProvider,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        native_limit_provider_with_nonstream(
            before_limit,
            after_limit,
            stop,
            json_limit_text.map_or(LimitFixtureReply::Success, LimitFixtureReply::Cap),
        )
        .await
    }

    #[derive(Clone, Copy)]
    enum LimitFixtureReply {
        Success,
        JsonUsageMissingInput,
        JsonUsageExplicitZero,
        FallbackChain,
        FallbackChainUnattributed,
        Cap(&'static str),
        Retryable,
    }

    async fn native_limit_provider_with_nonstream(
        before_limit: &'static str,
        after_limit: &'static str,
        stop: &'static str,
        nonstream: LimitFixtureReply,
    ) -> (
        zeroclaw_providers::anthropic::AnthropicModelProvider,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        native_stream_fixture(
            [LIMIT_OPEN, before_limit, LIMIT_TAIL, after_limit, stop].concat(),
            nonstream,
        )
        .await
    }

    async fn native_stream_fixture(
        sse: String,
        nonstream: LimitFixtureReply,
    ) -> (
        zeroclaw_providers::anthropic::AnthropicModelProvider,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use axum::response::IntoResponse;
        let address = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", address.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let request_count = Arc::clone(&calls);
        let app = Router::new().route(
            "/v1/messages",
            post(move |axum::Json(request): axum::Json<serde_json::Value>| {
                let sse = sse.clone();
                request_count.fetch_add(1, Ordering::Relaxed);
                async move {
                    if request["stream"] == true {
                        ([("content-type", "text/event-stream")], sse).into_response()
                    } else {
                        match nonstream {
                            LimitFixtureReply::Cap(text) => axum::Json(serde_json::json!({
                                "content": [{"type": "text", "text": text}],
                                "stop_reason": "max_tokens",
                                "usage": {"input_tokens": 6, "output_tokens": 3},
                            }))
                            .into_response(),
                            LimitFixtureReply::Success => axum::Json(serde_json::json!({
                                "content": [{"type": "text", "text": "recovered"}],
                                "stop_reason": "end_turn",
                                "usage": {"input_tokens": 11, "output_tokens": 4},
                            }))
                            .into_response(),
                            LimitFixtureReply::JsonUsageMissingInput | LimitFixtureReply::JsonUsageExplicitZero => {
                                let mut usage = serde_json::json!({"cache_read_input_tokens":4,"output_tokens":2});
                                if matches!(nonstream, LimitFixtureReply::JsonUsageExplicitZero) {
                                    usage["input_tokens"] = serde_json::json!(0);
                                }
                                axum::Json(serde_json::json!({"model":"wire-model-version", "content":[{"type":"text", "text":"done"}], "stop_reason":"end_turn", "usage":usage})).into_response()
                            }
                            LimitFixtureReply::FallbackChain | LimitFixtureReply::FallbackChainUnattributed => {
                                let mut prior = serde_json::json!({
                                    "type": "message", "input_tokens": 7, "output_tokens": 2
                                });
                                if matches!(nonstream, LimitFixtureReply::FallbackChain) {
                                    prior["model"] = serde_json::json!("model-a");
                                }
                                axum::Json(serde_json::json!({
                                    "model": "model-b",
                                    "content": [{"type": "text", "text": "recovered"}],
                                    "stop_reason": "end_turn",
                                    "usage": {"input_tokens": 11, "output_tokens": 4, "iterations": [
                                        prior,
                                        {"type": "fallback_message", "model": "model-b", "input_tokens": 11, "output_tokens": 4}
                                    ]},
                                })).into_response()
                            }
                            LimitFixtureReply::Retryable => (
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                "fixture temporarily unavailable",
                            )
                                .into_response(),
                        }
                    }
                }
            }),
        );
        let server =
            zeroclaw_spawn::spawn!(async move { axum::serve(address, app).await.unwrap() });
        let provider =
            zeroclaw_providers::anthropic::AnthropicModelProvider::builder("limit-fixture")
                .credential(Some("fixture-only"))
                .base_url(&base)
                .build();
        (provider, calls, server)
    }

    async fn stream_with_optional_output(
        visible: bool,
        output: Option<u64>,
    ) -> ProviderCallOutcome {
        let open = "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":8}}}\n\n";
        let text = concat!(
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"visible\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n"
        );
        let usage = output.map_or_else(
            || serde_json::json!({}),
            |output| serde_json::json!({"output_tokens": output}),
        );
        let delta = serde_json::json!({
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn"},
            "usage": usage,
        });
        let text = if visible { text } else { "" };
        let sse = format!("{open}{text}data: {delta}\n\n{LIMIT_CLOSE}");
        let (native, calls, server) = native_stream_fixture(sse, LimitFixtureReply::Success).await;
        let provider =
            ReliableModelProvider::new("test", vec![("primary".into(), Box::new(native))], 0, 0);
        let outcome = call_native_limit(
            &recovery_test_ctx(&NoopObserver, &PacingConfig::default()),
            &provider,
        )
        .await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        let expected_requests = if visible { 1 } else { 2 };
        assert_eq!(calls.load(Ordering::Relaxed), expected_requests);
        assert_eq!(outcome.attempts.len(), expected_requests);
        let expected_text = if visible { "visible" } else { "recovered" };
        assert_eq!(
            outcome.chat_result.as_ref().unwrap().text.as_deref(),
            Some(expected_text)
        );
        outcome
    }

    async fn settle_rejected_stream_rows(
        attempts: &[zeroclaw_providers::dispatch::AccountedAttempt],
    ) -> Vec<zeroclaw_config::cost::types::CostRecord> {
        let workspace = tempfile::tempdir().unwrap();
        let tracker = Arc::new(
            crate::cost::CostTracker::new(
                zeroclaw_config::schema::CostConfig {
                    enabled: true,
                    ..Default::default()
                },
                workspace.path(),
            )
            .unwrap(),
        );
        let pricing = Arc::new(std::collections::HashMap::from([(
            "primary".into(),
            [
                ("requested-model.input".into(), 1.0),
                ("requested-model.output".into(), 2.0),
            ]
            .into_iter()
            .collect(),
        )]));
        let context = ToolLoopCostTrackingContext::new(tracker, pricing);
        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(
                Some(context),
                crate::agent::cost::settle_provider_attempts(attempts, None),
            )
            .await
            .unwrap();
        match std::fs::read_to_string(workspace.path().join("state/costs.jsonl")) {
            Ok(rows) => rows
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("reading isolated cost ledger: {error}"),
        }
    }

    #[tokio::test]
    async fn rejected_native_stream_does_not_price_omitted_output() {
        use zeroclaw_providers::dispatch::{AttemptUsageOutcome, InvalidUsageReason};

        // Check the control before the failing case, including its durable row.
        let zero = stream_with_optional_output(false, Some(0)).await;
        let rows = settle_rejected_stream_rows(&zero.attempts[..1]).await;
        let [row] = rows.as_slice() else {
            panic!("expected one rejected cost row for measured zero: {rows:?}");
        };
        assert_eq!((row.usage.input_tokens, row.usage.output_tokens), (8, 0));
        assert!((row.usage.cost_usd - 8.0 / 1_000_000.0).abs() < 1e-12);

        let omitted = stream_with_optional_output(false, None).await;
        let rejected = &omitted.attempts[..1];
        let rows = settle_rejected_stream_rows(rejected).await;
        assert!(
            matches!(rejected[0].outcome(), AttemptUsageOutcome::Invalid {
                observed,
                reason: InvalidUsageReason::MissingOutput,
            } if observed.input_tokens == Some(8) && observed.output_tokens.is_none())
                && rows.is_empty(),
            "rejected attempt: {:?}; ledger rows: {rows:?}",
            rejected[0].outcome()
        );
    }

    #[tokio::test]
    async fn unclassified_native_stream_cannot_price_incomplete_rejected_usage() {
        use zeroclaw_providers::dispatch::AttemptUsageOutcome;

        let outcome = stream_with_optional_output(true, None).await;
        assert!(
            matches!(outcome.attempts[0].outcome(), AttemptUsageOutcome::OutcomeUnknown {
                observed: Some(observed),
            } if observed.input_tokens == Some(8) && observed.output_tokens.is_none())
        );
        // A later protocol rejection settles these attempts without calling
        // the semantic-empty rejection recorder.
        let rows = settle_rejected_stream_rows(&outcome.attempts).await;
        assert!(rows.is_empty(), "unexpected rejected cost rows: {rows:?}");
    }

    #[tokio::test]
    async fn goal_rejected_stream_fallback_keeps_both_attempts_and_fences_successor() {
        use zeroclaw_config::cost::types::CostRecord;
        use zeroclaw_goal::{accounting::GoalOperationAccountingFactory, task::GoalTaskRegistry};

        for (output, expected_state) in [
            (None, GoalAccountingState::Invalid),
            (Some(0), GoalAccountingState::OutcomeUnknown),
        ] {
            let (store, factory, tracker, scope, directory) =
                crate::goal_accounting::tests::fixture().await;
            let accountant = factory.for_scope(scope.clone());
            let request = || GoalOperationRequest::new("primary", "requested-model");
            accountant.admit(request()).await.unwrap();
            GOAL_OPERATION_ACCOUNTING
                .scope(Some(accountant.clone()), async {
                    let outcome = stream_with_optional_output(false, output).await;
                    assert_goal_stream_settlement(
                        crate::agent::cost::settle_provider_attempts(&outcome.attempts, Some(1))
                            .await,
                        expected_state,
                    );
                })
                .await;

            let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
            assert_eq!(goal.accounting_state, expected_state, "output: {output:?}");
            assert!(goal.pending_call_id.is_none());
            assert_eq!(
                tracker
                    .get_strict_usage_totals_for_task_with_pricing(scope.task_id())
                    .unwrap()
                    .0,
                23,
            );
            let ledger =
                std::fs::read_to_string(directory.path().join("state/costs.jsonl")).unwrap();
            let records: Vec<CostRecord> = ledger
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let [rejected, fallback] = records.as_slice() else {
                panic!("expected one ledger row per physical attempt: {records:?}");
            };
            assert_eq!(
                (rejected.usage.input_tokens, rejected.usage.output_tokens),
                (8, 0),
            );
            assert_eq!(
                (fallback.usage.input_tokens, fallback.usage.output_tokens),
                (11, 4),
            );
            assert!(
                records
                    .iter()
                    .all(|row| row.task_id.as_deref() == Some(scope.task_id()))
            );
            let err = accountant.admit(request()).await.unwrap_err();
            assert!(err.to_string().contains("incomplete"), "{err:#}");
        }
    }

    async fn call_native_limit(
        ctx: &TurnCtx<'_>,
        provider: &dyn ModelProvider,
    ) -> ProviderCallOutcome {
        call_native_limit_with_messages(ctx, provider, &[ChatMessage::user("go")]).await
    }

    async fn call_native_limit_with_messages(
        ctx: &TurnCtx<'_>,
        provider: &dyn ModelProvider,
        messages: &[ChatMessage],
    ) -> ProviderCallOutcome {
        call_provider(
            ctx,
            provider,
            "primary",
            "requested-model",
            "requested-model",
            ChatRequest {
                messages,
                tools: None,
                thinking: None,
                thinking_level: None,
            },
            None,
            true,
            ToolRoundPolicy::Batch,
            0,
            None,
            &std::collections::HashSet::new(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn native_limit_recovery_expands_fallback_chain_after_stream_attempt() {
        use zeroclaw_providers::dispatch::{AttemptChargeability, AttemptUsageOutcome};

        const MALFORMED_LATER_USAGE: &str = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{},\"usage\":{\"output_tokens\":\"4\"}}\n\n";

        // Only the stream's own evidence settles its usage. A recovered reply
        // must neither weaken a final count nor complete a lower bound.
        for (after_limit, final_usage) in [("", true), (MALFORMED_LATER_USAGE, false)] {
            let (primary, calls, server) = native_limit_provider_with_nonstream(
                "",
                after_limit,
                LIMIT_CLOSE,
                LimitFixtureReply::FallbackChain,
            )
            .await;
            let provider = ReliableModelProvider::new(
                "test",
                vec![("primary".into(), Box::new(primary))],
                0,
                0,
            );
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let ctx = recovery_test_ctx(&observer, &pacing);
            let outcome = call_native_limit(&ctx, &provider).await;
            server.abort();
            assert_eq!(calls.load(Ordering::Relaxed), 2);
            assert_eq!(
                outcome.chat_result.unwrap().text.as_deref(),
                Some("recovered")
            );
            let attempts = outcome.attempts;
            assert_eq!(attempts.len(), 3);
            assert_native_limit_usage(attempts[0].outcome(), final_usage);
            for (attempt, (model, input, output)) in attempts[1..]
                .iter()
                .zip([("model-a", 7, 2), ("model-b", 11, 4)])
            {
                assert_eq!(attempt.model(), model);
                assert!(attempt.is_model_attributed());
                assert_eq!(attempt.chargeability(), AttemptChargeability::Billable);
                assert!(
                    matches!(
                        attempt.outcome(),
                        AttemptUsageOutcome::Complete(usage)
                            if usage.input_tokens == Some(input)
                                && usage.output_tokens == Some(output)
                    ),
                    "{attempt:?}"
                );
            }

            let recorder = Arc::new(CapSettlementRecorder::default());
            GOAL_OPERATION_ACCOUNTING
                .scope(Some(recorder.clone()), async {
                    crate::agent::cost::settle_provider_attempts(&attempts, Some(2))
                        .await
                        .unwrap();
                })
                .await;
            let settled = recorder.settled.lock();
            assert_eq!(settled.len(), 1);
            assert_eq!(
                settled[0].accounting_state,
                if final_usage {
                    GoalAccountingState::Complete
                } else {
                    GoalAccountingState::OutcomeUnknown
                }
            );
            assert_eq!(
                settled[0]
                    .events
                    .iter()
                    .map(|event| (event.usage.input_tokens, event.usage.output_tokens))
                    .collect::<Vec<_>>(),
                vec![(Some(12), Some(3)), (Some(7), Some(2)), (Some(11), Some(4)),]
            );
        }
    }

    #[tokio::test]
    async fn dropped_fallback_handoff_settles_attributed_and_unattributed_attempts_once() {
        use crate::agent::turn::execution::ProviderCallHandoff;
        use std::collections::HashMap;
        use zeroclaw_providers::dispatch::{AccountedChatScope, ProviderDispatch};

        for attributed in [true, false] {
            let reply = if attributed {
                LimitFixtureReply::FallbackChain
            } else {
                LimitFixtureReply::FallbackChainUnattributed
            };
            let (provider, calls, server) =
                native_limit_provider_with_nonstream("", "", LIMIT_CLOSE, reply).await;
            let workspace = tempfile::TempDir::new().unwrap();
            let tracker = Arc::new(
                crate::cost::CostTracker::new(
                    zeroclaw_config::schema::CostConfig::default(),
                    workspace.path(),
                )
                .unwrap(),
            );
            let rates = HashMap::from([
                ("model-a.input".to_string(), 1.0),
                ("model-a.output".to_string(), 2.0),
                ("model-b.input".to_string(), 3.0),
                ("model-b.output".to_string(), 4.0),
                ("(unattributed).input".to_string(), 99.0),
                ("(unattributed).output".to_string(), 99.0),
            ]);
            let ctx = ToolLoopCostTrackingContext::new(
                tracker,
                Arc::new(HashMap::from([("limit-fixture".to_string(), rates)])),
            );
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let task = zeroclaw_spawn::spawn!(async move {
                TOOL_LOOP_COST_TRACKING_CONTEXT
                    .scope(Some(ctx), async move {
                        let scope = AccountedChatScope::new();
                        let _handoff = ProviderCallHandoff::new(&scope);
                        let messages = [ChatMessage::user("go")];
                        scope
                            .scope(ProviderDispatch::from_ref(&provider).chat(
                                ChatRequest {
                                    messages: &messages,
                                    tools: None,
                                    thinking: None,
                                    thinking_level: None,
                                },
                                "model-a",
                                None,
                            ))
                            .await
                            .expect("fallback response");
                        ready_tx.send(()).unwrap();
                        std::future::pending::<()>().await;
                    })
                    .await;
            });
            tokio::time::timeout(std::time::Duration::from_secs(10), ready_rx)
                .await
                .expect("decoded fallback")
                .expect("task alive");
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            let stored = std::fs::read_to_string(workspace.path().join("state/costs.jsonl"))
                .expect("cost ledger");
            let rows: Vec<zeroclaw_config::cost::types::CostRecord> = stored
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(rows.len(), 2);
            assert_eq!(
                rows[0].usage.model,
                if attributed {
                    "model-a"
                } else {
                    "(unattributed)"
                }
            );
            assert_eq!(rows[0].usage.pricing_available, attributed);
            assert_eq!(
                rows[0].usage.unpriced_tokens,
                if attributed { 0 } else { 9 }
            );
            assert_eq!(rows[1].usage.model, "model-b");
            assert!(rows[1].usage.pricing_available);
            assert!(rows[1].usage.cost_usd > 0.0);
            server.abort();
        }
    }

    #[tokio::test]
    async fn native_output_limit_recovers_only_without_output_or_tool_activity() {
        const TEXT: &str = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"partial answer\"}}\n\n";
        const TOOL: &str = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"tool_use\",\"input\":{}}}\n\n";
        const BAD_TEXT: &str =
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\"}}\n\n";
        const EMPTY_START: &str = concat!(
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        );
        const BAD_START: &str = concat!(
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        );
        const NONEMPTY_START: &str = concat!(
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"already written\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        );
        const PARTIAL_MARKER: &str = concat!(
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"<eom\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        );
        const COMPLETE_MARKER: &str = concat!(
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"<eom\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\">\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        );
        const MISSING_REASON: &str = "data: {\"type\":\"message_delta\",\"delta\":{}}\n\n";
        const NONE_LITERAL: &str =
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"none\"}}\n\n";
        const NULL: &str =
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":null}}\n\n";
        for (before, after, backup, reliable, successful, final_usage) in [
            (TEXT, "", true, true, false, true),
            ("", TOOL, true, true, false, false),
            (BAD_TEXT, "", true, true, false, true),
            (BAD_START, "", true, true, false, true),
            (NONEMPTY_START, "", true, true, false, true),
            (EMPTY_START, "", true, true, true, true),
            (PARTIAL_MARKER, "", true, true, false, true),
            (COMPLETE_MARKER, "", true, true, true, true),
            (MISSING_REASON, "", true, true, true, true),
            ("", MISSING_REASON, true, true, true, true),
            ("", NONE_LITERAL, true, true, false, false),
            (NULL, "", true, true, true, true),
            ("", NULL, true, true, true, true),
            ("", "", true, true, true, true),
            ("", "", false, true, true, true),
            ("", "", false, false, false, true),
        ] {
            let (primary, calls, server) =
                native_limit_provider(before, after, LIMIT_CLOSE, None).await;
            let backup_calls = Arc::new(AtomicUsize::new(0));
            let provider: Box<dyn ModelProvider> = if reliable {
                let mut entries: Vec<(String, Box<dyn ModelProvider>)> =
                    vec![("primary".into(), Box::new(primary))];
                if backup {
                    entries.push((
                        "rescue".into(),
                        Box::new(RefusalRescueProvider {
                            non_stream_calls: backup_calls.clone(),
                        }),
                    ));
                }
                Box::new(ReliableModelProvider::new("test", entries, 0, 0))
            } else {
                Box::new(primary)
            };
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let ctx = recovery_test_ctx(&observer, &pacing);
            let outcome = call_native_limit(&ctx, provider.as_ref()).await;
            server.abort();
            assert_eq!(
                calls.load(Ordering::Relaxed),
                1 + usize::from(successful && !backup)
            );
            assert_eq!(
                backup_calls.load(Ordering::Relaxed),
                usize::from(successful && backup),
                "{before:?}"
            );
            assert_eq!(outcome.attempts.len(), 1 + usize::from(successful));
            assert_eq!(outcome.accepted_route.is_some(), successful);
            assert_native_limit_usage(outcome.attempts[0].outcome(), final_usage);
            if successful {
                assert_eq!(
                    outcome.chat_result.unwrap().usage.unwrap().input_tokens,
                    Some(11)
                );
            } else {
                let failure = outcome.chat_result.unwrap_err();
                assert!(zeroclaw_providers::anthropic_incomplete_from_error(&failure).is_some());
                assert!(!zeroclaw_providers::reliable::is_context_window_exceeded(
                    &failure.context("token limit exceeded"),
                ));
            }
        }
    }

    fn assert_native_limit_usage(
        outcome: &zeroclaw_providers::dispatch::AttemptUsageOutcome,
        final_usage: bool,
    ) {
        use zeroclaw_providers::dispatch::AttemptUsageOutcome::{Complete, OutcomeUnknown};
        let usage = match (outcome, final_usage) {
            (Complete(usage), true)
            | (
                OutcomeUnknown {
                    observed: Some(usage),
                },
                false,
            ) => usage,
            _ => panic!("unexpected cap accounting {outcome:?}, final={final_usage}"),
        };
        assert_eq!(
            (
                usage.input_tokens,
                usage.output_tokens,
                usage.cached_input_tokens,
                usage.cache_creation_input_tokens,
            ),
            (Some(12), Some(3), Some(4), Some(2)),
        );
    }

    #[tokio::test]
    async fn native_output_limit_untrusted_work_or_stop_never_dispatches_backup() {
        const MALFORMED_STOP: &str = concat!(
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n",
            "data: {\"type\":\"ping\"}\n\n",
        );
        for (label, before, stop, recover) in [
            (
                "named server work missing type",
                "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"server_tool_use\",\"id\":\"srvtoolu_1\",\"name\":\"web_search\"}}\n\n",
                LIMIT_CLOSE,
                false,
            ),
            (
                "named work delta disagreeing with ping",
                "event: content_block_delta\ndata: {\"type\":\"ping\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n",
                LIMIT_CLOSE,
                false,
            ),
            (
                "no work payload",
                "event: content_block_stop\n\n",
                LIMIT_CLOSE,
                false,
            ),
            (
                "typed work under an extension name",
                concat!(
                    "event: future_extension\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                ),
                LIMIT_CLOSE,
                false,
            ),
            (
                "leading space before the event field",
                " event: ping\ndata: {\"type\":\"ping\"}\n\n",
                LIMIT_CLOSE,
                false,
            ),
            ("multi-data stop", "", MALFORMED_STOP, false),
            (
                "normal ping and extension",
                concat!(
                    "event: ping\ndata: {\"type\":\"ping\"}\n\n",
                    "event: future_extension\ndata: {\"type\":\"future_extension\"}\n\n",
                ),
                LIMIT_CLOSE,
                true,
            ),
        ] {
            let (primary, calls, server) = native_limit_provider(before, "", stop, None).await;
            let backup = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new(
                "test",
                vec![
                    ("primary".into(), Box::new(primary)),
                    (
                        "rescue".into(),
                        Box::new(RefusalRescueProvider {
                            non_stream_calls: backup.clone(),
                        }),
                    ),
                ],
                0,
                0,
            );
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let ctx = recovery_test_ctx(&observer, &pacing);
            let outcome = call_native_limit(&ctx, &provider).await;
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
            assert_eq!(calls.load(Ordering::Relaxed), 1, "{label}");
            assert_eq!(
                backup.load(Ordering::Relaxed),
                usize::from(recover),
                "{label}"
            );
            assert_eq!(outcome.attempts.len(), 1 + usize::from(recover), "{label}");
            assert_eq!(outcome.accepted_route.is_some(), recover, "{label}");
            assert_native_limit_usage(outcome.attempts[0].outcome(), recover);
            if recover {
                assert_eq!(
                    outcome.chat_result.unwrap().usage.unwrap().input_tokens,
                    Some(11)
                );
            } else {
                let error = outcome.chat_result.unwrap_err();
                assert!(
                    zeroclaw_providers::anthropic_incomplete_from_error(&error)
                        .is_some_and(|cap| cap.output_limit_usage().is_some()),
                    "{label}"
                );
            }
        }
    }

    #[tokio::test]
    async fn native_output_limit_nested_outer_index_exceeds_inner() {
        check_native_output_limit_nested_route(true).await;
    }

    #[tokio::test]
    async fn native_output_limit_nested_inner_index_exceeds_outer() {
        check_native_output_limit_nested_route(false).await;
    }

    async fn check_native_output_limit_nested_route(outer_predecessors: bool) {
        let (primary, primary_calls, server) =
            native_limit_provider("", "", LIMIT_CLOSE, None).await;
        let first_skipped = Arc::new(AtomicUsize::new(0));
        let second_skipped = Arc::new(AtomicUsize::new(0));
        let backup = Arc::new(AtomicUsize::new(0));
        let nonstream = |name: &str, calls: &Arc<AtomicUsize>| {
            let provider: Box<dyn ModelProvider> = Box::new(RefusalRescueProvider {
                non_stream_calls: Arc::clone(calls),
            });
            (name.to_owned(), provider)
        };
        let predecessors = || {
            vec![
                nonstream("skipped-a", &first_skipped),
                nonstream("skipped-b", &second_skipped),
            ]
        };
        let mut inner = if outer_predecessors {
            Vec::new()
        } else {
            predecessors()
        };
        inner.push(("native-leaf".into(), Box::new(primary)));
        let mut outer = if outer_predecessors {
            predecessors()
        } else {
            Vec::new()
        };
        outer.push((
            "selected-inner".into(),
            Box::new(ReliableModelProvider::new("inner", inner, 0, 0)),
        ));
        outer.push(nonstream("rescue", &backup));
        let provider = zeroclaw_providers::router::RouterModelProvider::new(
            "router",
            vec![(
                "outer".into(),
                Box::new(ReliableModelProvider::new("outer", outer, 0, 0)),
            )],
            vec![],
            "requested-model".into(),
        );
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let ctx = recovery_test_ctx(&observer, &pacing);
        let outcome = call_native_limit(&ctx, &provider).await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        assert_eq!(
            (
                primary_calls.load(Ordering::Relaxed),
                first_skipped.load(Ordering::Relaxed),
                second_skipped.load(Ordering::Relaxed),
                backup.load(Ordering::Relaxed),
            ),
            (1, 0, 0, 1),
            "only the physical native stream and the outer suffix may dispatch",
        );
        let [rejected, accepted] = outcome.attempts.as_slice() else {
            panic!("expected the two physical attempts: {:?}", outcome.attempts);
        };
        assert_eq!(rejected.provider_ref(), "native-leaf");
        assert_eq!(accepted.provider_ref(), "rescue");
        assert_native_limit_usage(rejected.outcome(), true);
        assert_eq!(
            outcome.chat_result.unwrap().usage.unwrap().input_tokens,
            Some(11),
        );
    }

    #[tokio::test]
    async fn native_output_limit_nested_inner_suffix_then_fresh_sibling() {
        use zeroclaw_api::model_provider::{AnthropicIncompleteError, AnthropicIncompleteReason};
        use zeroclaw_providers::model_pin::ModelPinnedProvider;
        use zeroclaw_providers::reliable::scope_provider_attempt_allowlist;

        #[derive(Clone, Copy)]
        enum Reply {
            Text,
            Auth,
            Context,
            VisibleLimit,
        }

        struct Backup {
            name: &'static str,
            reply: Reply,
            calls: Arc<std::sync::Mutex<Vec<(&'static str, String)>>>,
        }

        impl Attributable for Backup {
            fn role(&self) -> Role {
                Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
            }

            fn alias(&self) -> &str {
                self.name
            }
        }

        #[async_trait]
        impl ModelProvider for Backup {
            async fn chat_with_system(
                &self,
                _: Option<&str>,
                _: &str,
                _: &str,
                _: Option<f64>,
            ) -> Result<String> {
                panic!("the structured route must be used")
            }

            async fn chat(
                &self,
                request: ChatRequest<'_>,
                model: &str,
                _: Option<f64>,
            ) -> Result<ChatResponse> {
                self.calls.lock().unwrap().push((self.name, model.into()));
                match self.reply {
                    Reply::Context if request.messages.len() > 1 => {
                        Err(anyhow::Error::msg("context_length_exceeded"))
                    }
                    Reply::Text | Reply::Context => Ok(ChatResponse {
                        text: Some("accepted backup".into()),
                        tool_calls: Vec::new(),
                        usage: Some(TokenUsage {
                            input_tokens: Some(11),
                            output_tokens: Some(4),
                            ..Default::default()
                        }),
                        reasoning_content: None,
                    }),
                    Reply::Auth => Err(anyhow::Error::msg("401 Unauthorized")),
                    Reply::VisibleLimit => Err(AnthropicIncompleteError::new(
                        AnthropicIncompleteReason::OutputLimit,
                        Some(TokenUsage {
                            input_tokens: Some(5),
                            output_tokens: Some(1),
                            ..Default::default()
                        }),
                        false,
                        Some("partial backup".into()),
                    )
                    .into()),
                }
            }
        }

        for (label, first_reply, visible, expected) in [
            (
                "inner accepted",
                Reply::Text,
                &["first", "second", "fresh"][..],
                &["first"][..],
            ),
            (
                "inner advances",
                Reply::Auth,
                &["first", "second", "fresh"][..],
                &["first", "second"][..],
            ),
            (
                "outer fresh",
                Reply::Auth,
                &["first", "fresh"][..],
                &["first", "fresh"][..],
            ),
            (
                "preserve later auth",
                Reply::Auth,
                &["first"][..],
                &["first"][..],
            ),
            ("preserve origin", Reply::Text, &[][..], &[][..]),
            (
                "preserve real context error",
                Reply::Context,
                &["first"][..],
                &["first"][..],
            ),
            (
                "trim within inner budget",
                Reply::Context,
                &["first"][..],
                &["first", "first"][..],
            ),
            (
                "visible inner cap",
                Reply::VisibleLimit,
                &["first", "second", "fresh"][..],
                &["first"][..],
            ),
        ] {
            let (native, primary_calls, server) =
                native_limit_provider("", "", LIMIT_CLOSE, None).await;
            let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
            let backup = |name: &'static str, reply| {
                let provider: Box<dyn ModelProvider> = Box::new(Backup {
                    name,
                    reply,
                    calls: Arc::clone(&calls),
                });
                (name.to_owned(), provider)
            };
            let inner = ReliableModelProvider::new(
                "nested",
                vec![
                    backup("predecessor", Reply::Text),
                    ("native-leaf".into(), Box::new(native)),
                    backup("first", first_reply),
                    backup("second", Reply::Text),
                ],
                u32::from(label == "trim within inner budget"),
                0,
            );
            let pinned = ModelPinnedProvider::builder("pin")
                .pinned_model("pinned-inner")
                .inner(Box::new(inner))
                .build();
            let sibling =
                ReliableModelProvider::new("nested", vec![backup("fresh", Reply::Text)], 0, 0);
            let outer = ReliableModelProvider::new(
                "outer",
                vec![
                    ("selected-inner".into(), Box::new(pinned)),
                    ("sibling".into(), Box::new(sibling)),
                ],
                2,
                0,
            );
            let provider = zeroclaw_providers::router::RouterModelProvider::new(
                "router",
                vec![("outer".into(), Box::new(outer))],
                vec![],
                "requested-model".into(),
            );
            let allowed = ["selected-inner", "sibling", "native-leaf", "predecessor"]
                .into_iter()
                .chain(visible.iter().copied())
                .map(str::to_owned)
                .collect();
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let ctx = recovery_test_ctx(&observer, &pacing);
            let messages = [
                ChatMessage::user("an earlier question"),
                ChatMessage::assistant("an earlier answer"),
                ChatMessage::user("go"),
            ];
            let outcome = scope_provider_attempt_allowlist(
                Some(Arc::new(allowed)),
                call_native_limit_with_messages(&ctx, &provider, &messages),
            )
            .await;
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
            assert_eq!(primary_calls.load(Ordering::Relaxed), 1, "{label}");
            {
                let actual = calls.lock().unwrap();
                let actual_names: Vec<_> = actual.iter().map(|(name, _)| *name).collect();
                assert_eq!(actual_names, expected, "{label}");
                for (name, model) in actual.iter() {
                    let expected_model = if *name == "fresh" {
                        "requested-model"
                    } else {
                        "pinned-inner"
                    };
                    assert_eq!(model, expected_model, "{label}: {name}");
                }
            }
            let attempts: Vec<_> = outcome.attempts.iter().map(|a| a.provider_ref()).collect();
            assert_eq!(
                attempts,
                [&["native-leaf"][..], expected].concat(),
                "{label}"
            );
            assert_native_limit_usage(outcome.attempts[0].outcome(), true);
            if label == "visible inner cap" {
                assert!(matches!(
                    outcome.attempts[1].outcome(),
                    zeroclaw_providers::dispatch::AttemptUsageOutcome::OutcomeUnknown {
                        observed: Some(usage)
                    } if usage.input_tokens == Some(5) && usage.output_tokens == Some(1)
                ));
            }

            match label {
                "preserve origin" | "visible inner cap" => {
                    let error = outcome.chat_result.unwrap_err();
                    let cap = zeroclaw_providers::anthropic_incomplete_from_error(&error).unwrap();
                    assert_eq!(cap.reason, AnthropicIncompleteReason::OutputLimit);
                    let last_input = if expected.is_empty() { 12 } else { 5 };
                    assert_eq!(
                        cap.output_limit_usage().unwrap().input_tokens,
                        Some(last_input)
                    );
                    assert!(outcome.accepted_route.is_none());
                }
                "preserve later auth" | "preserve real context error" => {
                    let error = outcome.chat_result.unwrap_err();
                    assert!(zeroclaw_providers::anthropic_incomplete_from_error(&error).is_none());
                    let cause = error
                        .chain()
                        .find_map(|cause| cause.downcast_ref::<ReliableProviderTerminalFailure>())
                        .expect("later auth termination");
                    assert_eq!(
                        cause.kind(),
                        if label == "preserve later auth" {
                            ReliableProviderTerminalFailureKind::Authentication
                        } else {
                            ReliableProviderTerminalFailureKind::ContextWindow
                        },
                    );
                    assert_eq!(cause.provider(), Some("first"));
                    assert!(outcome.accepted_route.is_none());
                }
                _ => {
                    let accepted = outcome.accepted_route.unwrap();
                    assert_eq!(
                        accepted.provider_ref(),
                        *expected.last().unwrap(),
                        "{label}"
                    );
                    assert!(accepted.fallback().is_some(), "{label}");
                    assert_eq!(
                        outcome.chat_result.unwrap().usage.unwrap().input_tokens,
                        Some(11)
                    );
                    if label == "inner accepted" {
                        check_priced_nested_limit_settlement(&outcome.attempts).await;
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn native_output_limit_nested_sole_uses_one_operation() {
        for reply in [
            LimitFixtureReply::Success,
            LimitFixtureReply::Cap(""),
            LimitFixtureReply::Retryable,
        ] {
            let (native, calls, server) =
                native_limit_provider_with_nonstream("", "", LIMIT_CLOSE, reply).await;
            let inner = ReliableModelProvider::new(
                "inner",
                vec![("native-leaf".into(), Box::new(native))],
                2,
                0,
            );
            let outer = ReliableModelProvider::new(
                "outer",
                vec![("selected-inner".into(), Box::new(inner))],
                3,
                0,
            );
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let ctx = recovery_test_ctx(&observer, &pacing);
            let outcome = call_native_limit(&ctx, &outer).await;
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
            let expected = if matches!(reply, LimitFixtureReply::Retryable) {
                4
            } else {
                2
            };
            assert_eq!(calls.load(Ordering::Relaxed), expected);
            assert_eq!(outcome.attempts.len(), expected);
            assert!(
                outcome
                    .attempts
                    .iter()
                    .all(|attempt| attempt.provider_ref() == "native-leaf")
            );
            if matches!(reply, LimitFixtureReply::Success) {
                let accepted = outcome.accepted_route.unwrap();
                assert_eq!(accepted.provider_ref(), "native-leaf");
                assert!(accepted.fallback().is_none());
                assert_eq!(
                    outcome.chat_result.unwrap().usage.unwrap().input_tokens,
                    Some(11)
                );
            } else if matches!(reply, LimitFixtureReply::Cap(_)) {
                let error = outcome.chat_result.unwrap_err();
                let cap = zeroclaw_providers::anthropic_incomplete_from_error(&error).unwrap();
                assert_eq!(cap.output_limit_usage().unwrap().input_tokens, Some(6));
                assert!(outcome.accepted_route.is_none());
            } else {
                let error = outcome.chat_result.unwrap_err();
                assert!(zeroclaw_providers::anthropic_incomplete_from_error(&error).is_none());
                assert!(outcome.accepted_route.is_none());
            }
        }
    }

    async fn check_priced_nested_limit_settlement(
        attempts: &[zeroclaw_providers::dispatch::AccountedAttempt],
    ) {
        let workspace = tempfile::tempdir().unwrap();
        let tracker = Arc::new(
            crate::cost::CostTracker::new(
                zeroclaw_config::schema::CostConfig {
                    enabled: true,
                    ..Default::default()
                },
                workspace.path(),
            )
            .unwrap(),
        );
        let pricing = [
            (
                "native-leaf",
                &[
                    ("input", 10.0),
                    ("cached_input", 20.0),
                    ("cache_write", 30.0),
                    ("output", 50.0),
                ][..],
            ),
            ("first", &[("input", 5.0), ("output", 7.0)][..]),
        ]
        .into_iter()
        .map(|(provider, rates)| {
            (
                provider.to_owned(),
                rates
                    .iter()
                    .map(|(dimension, rate)| (format!("pinned-inner.{dimension}"), *rate))
                    .collect(),
            )
        })
        .collect();
        let context = ToolLoopCostTrackingContext::new(tracker, Arc::new(pricing));
        let totals = Arc::clone(&context.turn_usage);
        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(context), async {
                crate::agent::cost::settle_provider_attempts(attempts, Some(1))
                    .await
                    .unwrap();
            })
            .await;
        let totals = *totals.lock();
        assert_eq!(
            (
                totals.input_tokens,
                totals.output_tokens,
                totals.last_input_tokens
            ),
            (23, 7, 11)
        );
        let cap_cost = (6.0 * 10.0 + 4.0 * 20.0 + 2.0 * 30.0 + 3.0 * 50.0) / 1_000_000.0;
        let accepted_cost = (11.0 * 5.0 + 4.0 * 7.0) / 1_000_000.0;
        assert!(
            (totals.cost_usd - cap_cost - accepted_cost).abs() < 1e-12,
            "{totals:?}"
        );
        let rows = std::fs::read_to_string(workspace.path().join("state/costs.jsonl")).unwrap();
        assert_eq!(rows.lines().count(), 2);
    }

    #[tokio::test]
    async fn native_output_limit_json_marker_recovery_matches_sse() {
        for (text, recover) in [
            ("<eom", false),
            ("<eom>", true),
            ("<think>hidden</think>", true),
        ] {
            let (primary, primary_calls, server) =
                native_limit_provider("", "", LIMIT_CLOSE, Some(text)).await;
            let backup_calls = Arc::new(AtomicUsize::new(0));
            let provider = ReliableModelProvider::new(
                "test",
                vec![
                    ("primary".into(), Box::new(primary)),
                    (
                        "backup".into(),
                        Box::new(RefusalRescueProvider {
                            non_stream_calls: Arc::clone(&backup_calls),
                        }),
                    ),
                ],
                0,
                0,
            );
            let result = provider
                .chat(
                    ChatRequest {
                        messages: &[ChatMessage::user("go")],
                        tools: None,
                        thinking: None,
                        thinking_level: None,
                    },
                    "requested-model",
                    None,
                )
                .await;
            server.abort();
            assert_eq!(primary_calls.load(Ordering::Relaxed), 1);
            assert_eq!(
                backup_calls.load(Ordering::Relaxed),
                usize::from(recover),
                "{text}"
            );
            if recover {
                assert_eq!(result.unwrap().text.as_deref(), Some("rescued"));
            } else {
                assert!(
                    zeroclaw_providers::anthropic_incomplete_from_error(&result.unwrap_err())
                        .is_some()
                );
            }
        }
    }

    struct PendingLimitBackup {
        started: Arc<tokio::sync::Notify>,
        calls: AtomicUsize,
    }

    impl Attributable for PendingLimitBackup {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            "pending"
        }
    }

    #[async_trait]
    impl ModelProvider for PendingLimitBackup {
        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> Result<String> {
            if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
                self.started.notify_one();
                std::future::pending().await
            } else {
                Ok("fresh turn recovered".into())
            }
        }
    }

    #[tokio::test]
    async fn native_output_limit_drop_during_recovery_settles_only_rejected_attempt() {
        check_native_output_limit_cancellation(true, false, None).await;
        check_native_output_limit_cancellation(true, true, None).await;
    }

    #[tokio::test]
    async fn native_output_limit_cooperative_cancel_settles_only_rejected_attempt() {
        check_native_output_limit_cancellation(false, false, None).await;
        check_native_output_limit_cancellation(false, true, None).await;
    }

    #[derive(Default)]
    struct CapSettlementRecorder {
        abandonment: parking_lot::Mutex<Option<GoalAbandonmentSettlement>>,
        settled: parking_lot::Mutex<Vec<GoalOperationSettlement>>,
    }

    #[async_trait]
    impl GoalOperationAccounting for CapSettlementRecorder {
        async fn admit(&self, _: GoalOperationRequest) -> Result<()> {
            Ok(())
        }

        fn admission_guard(&self) -> Result<GoalOperationGuard> {
            Ok(GoalOperationGuard::new(()))
        }

        fn set_abandonment_settlement(&self, source: GoalAbandonmentSettlement) {
            self.abandonment.lock().replace(source);
        }

        async fn begin_dispatch(&self) -> Result<GoalDispatchStart> {
            Ok(GoalDispatchStart::new(
                Arc::new(tokio::sync::Mutex::new(())).lock_owned().await,
            ))
        }

        async fn settle(&self, settlement: GoalOperationSettlement) -> Result<()> {
            self.settled.lock().push(settlement);
            Ok(())
        }

        async fn release_unstarted(&self) -> Result<()> {
            Ok(())
        }

        async fn pricing_complete(&self) -> Result<bool> {
            Ok(true)
        }
    }

    #[tokio::test]
    async fn goal_native_output_limit_drop_leaves_settlement_to_goal() {
        let recorder = Arc::new(CapSettlementRecorder::default());
        GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(recorder.clone()),
                check_native_output_limit_cancellation(true, false, Some(&recorder)),
            )
            .await;
    }

    #[tokio::test]
    async fn goal_native_output_limit_recovery_with_final_usage_settles_complete() {
        check_goal_native_output_limit(true, true).await;
    }

    #[tokio::test]
    async fn goal_native_output_limit_recovery_with_lower_bound_usage_stays_unknown() {
        check_goal_native_output_limit(false, true).await;
    }

    #[tokio::test]
    async fn goal_native_output_limit_denied_recovery_with_final_usage_settles_complete() {
        check_goal_native_output_limit(true, false).await;
    }

    async fn check_goal_native_output_limit(
        final_usage: bool,
        recover: bool,
    ) -> Vec<zeroclaw_providers::dispatch::AccountedAttempt> {
        check_goal_native_output_limit_with_suffix(final_usage, recover, "", final_usage).await
    }

    async fn check_goal_native_output_limit_with_suffix(
        final_usage: bool,
        recover: bool,
        suffix: &str,
        expected_complete: bool,
    ) -> Vec<zeroclaw_providers::dispatch::AccountedAttempt> {
        let cap = if final_usage {
            LIMIT_TAIL
        } else {
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"}}\n\n"
        };
        let (primary, calls, server) = native_stream_fixture(
            [LIMIT_OPEN, cap, suffix, LIMIT_CLOSE].concat(),
            LimitFixtureReply::Success,
        )
        .await;
        let provider: Box<dyn ModelProvider> = if recover {
            Box::new(ReliableModelProvider::new(
                "test",
                vec![("primary".into(), Box::new(primary))],
                0,
                0,
            ))
        } else {
            Box::new(primary)
        };
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let ctx = recovery_test_ctx(&observer, &pacing);
        let recorder = Arc::new(CapSettlementRecorder::default());
        let attempts = GOAL_OPERATION_ACCOUNTING
            .scope(Some(recorder.clone()), async {
                let outcome = call_native_limit(&ctx, provider.as_ref()).await;
                if recover {
                    assert_eq!(
                        outcome.chat_result.unwrap().text.as_deref(),
                        Some("recovered"),
                    );
                } else {
                    assert!(
                        zeroclaw_providers::anthropic_incomplete_from_error(
                            &outcome.chat_result.unwrap_err()
                        )
                        .is_some()
                    );
                }
                crate::agent::cost::settle_provider_attempts(
                    &outcome.attempts,
                    recover.then_some(1),
                )
                .await
                .unwrap();
                outcome.attempts
            })
            .await;
        let settled = recorder.settled.lock();
        assert_eq!(settled.len(), 1);
        assert_eq!(
            settled[0].accounting_state,
            if expected_complete {
                GoalAccountingState::Complete
            } else {
                GoalAccountingState::OutcomeUnknown
            }
        );
        let events = &settled[0].events;
        assert_eq!(events.len(), 1 + usize::from(recover));
        assert_eq!(events[0].usage.input_tokens, Some(12));
        assert_eq!(
            events[0].usage.output_tokens,
            Some(if final_usage { 3 } else { 1 })
        );
        assert_eq!(events[0].usage.cached_input_tokens, Some(4));
        assert_eq!(events[0].usage.cache_creation_input_tokens, Some(2));
        if recover {
            assert_eq!(events[1].usage.input_tokens, Some(11));
            assert_eq!(events[1].usage.output_tokens, Some(4));
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1 + usize::from(recover));
        server.abort();
        attempts
    }

    #[tokio::test]
    async fn goal_native_output_limit_final_usage_persists_and_gates_successor() {
        use crate::goal_accounting::{
            ModelProviderGoalUsagePricer, RuntimeGoalOperationAccountingFactory,
        };
        use std::collections::HashMap;
        use zeroclaw_goal::{accounting::GoalOperationAccountingFactory, task::GoalTaskRegistry};

        for (final_usage, suffix, expected_tokens, expected_state) in [
            (true, "", 30, GoalAccountingState::Complete),
            (false, "", 28, GoalAccountingState::OutcomeUnknown),
            (
                true,
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{},\"usage\":{\"output_tokens\":\"4\"}}\n\n",
                30,
                GoalAccountingState::OutcomeUnknown,
            ),
        ] {
            let attempts = check_goal_native_output_limit_with_suffix(
                final_usage,
                true,
                suffix,
                expected_state == GoalAccountingState::Complete,
            )
            .await;
            let (store, _fixture_factory, tracker, scope, _dir) =
                crate::goal_accounting::tests::fixture().await;
            let pricing = Arc::new(HashMap::from([(
                "primary".to_owned(),
                ["input", "output", "cached_input", "cache_write"]
                    .into_iter()
                    .map(|dimension| (format!("requested-model.{dimension}"), 1.0))
                    .collect(),
            )]));
            let factory = RuntimeGoalOperationAccountingFactory::new(
                store.clone() as Arc<dyn GoalTaskRegistry>,
                Arc::clone(&tracker),
                "main",
                Arc::new(ModelProviderGoalUsagePricer::new(pricing)),
            )
            .unwrap();
            let accountant = factory.for_scope(scope.clone());
            accountant
                .admit(GoalOperationRequest::new("primary", "requested-model"))
                .await
                .unwrap();
            GOAL_OPERATION_ACCOUNTING
                .scope(Some(accountant.clone()), async {
                    assert_goal_stream_settlement(
                        crate::agent::cost::settle_provider_attempts(&attempts, Some(1)).await,
                        expected_state,
                    );
                })
                .await;
            let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
            assert_eq!(goal.accounting_state, expected_state);
            assert!(goal.pending_call_id.is_none());
            assert_eq!(
                tracker
                    .get_strict_usage_totals_for_task_with_pricing(scope.task_id())
                    .unwrap()
                    .0,
                expected_tokens
            );
            let next = accountant
                .admit(GoalOperationRequest::new("primary", "requested-model"))
                .await;
            if expected_state == GoalAccountingState::Complete {
                next.unwrap();
                accountant.release_unstarted().await.unwrap();
            } else {
                assert!(next.unwrap_err().to_string().contains("incomplete"));
            }
        }
    }

    #[tokio::test]
    async fn goal_successful_anthropic_stream_requires_trustworthy_usage() {
        use crate::goal_accounting::{
            ModelProviderGoalUsagePricer, RuntimeGoalOperationAccountingFactory,
        };
        use std::collections::HashMap;
        use zeroclaw_goal::{accounting::GoalOperationAccountingFactory, task::GoalTaskRegistry};

        let cases = [
            (
                r#"{"input_tokens":6,"cache_read_input_tokens":null,"cache_creation_input_tokens":null,"output_tokens":1}"#,
                r#"{"input_tokens":null,"output_tokens":3}"#,
                GoalAccountingState::Complete,
                9,
            ),
            (
                r#"{"input_tokens":null,"output_tokens":1}"#,
                r#"{"input_tokens":null,"output_tokens":3}"#,
                GoalAccountingState::OutcomeUnknown,
                3,
            ),
            (
                r#"{"input_tokens":6,"cache_read_input_tokens":4,"cache_creation_input_tokens":2,"output_tokens":1}"#,
                r#"{"output_tokens":3}"#,
                GoalAccountingState::Complete,
                15,
            ),
            (
                r#"{"input_tokens":6,"cache_read_input_tokens":4,"cache_creation_input_tokens":2,"output_tokens":1}"#,
                r#"{"input_tokens":20,"output_tokens":3}"#,
                GoalAccountingState::Complete,
                29,
            ),
            (
                r#"{"input_tokens":"20","cache_read_input_tokens":4,"cache_creation_input_tokens":2,"output_tokens":1}"#,
                r#"{"output_tokens":3}"#,
                GoalAccountingState::OutcomeUnknown,
                9,
            ),
            (
                r#"{"input_tokens":6,"cache_read_input_tokens":"500","cache_creation_input_tokens":2,"output_tokens":1}"#,
                r#"{"output_tokens":3}"#,
                GoalAccountingState::OutcomeUnknown,
                11,
            ),
            (
                r#"{"output_tokens":1}"#,
                r#"{"output_tokens":3}"#,
                GoalAccountingState::OutcomeUnknown,
                3,
            ),
            (
                r#"{"input_tokens":6,"cache_read_input_tokens":4,"cache_creation_input_tokens":2,"output_tokens":1}"#,
                r#"{"input_tokens":"20","output_tokens":3}"#,
                GoalAccountingState::OutcomeUnknown,
                15,
            ),
            (
                r#"{"input_tokens":6,"cache_read_input_tokens":4,"cache_creation_input_tokens":2,"output_tokens":1}"#,
                r#"{"output_tokens":"3"}"#,
                GoalAccountingState::OutcomeUnknown,
                13,
            ),
        ];
        for (initial_usage, final_usage, expected_state, expected_tokens) in cases {
            let stream = format!(
                concat!(
                    "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"m\",\"role\":\"assistant\",\"content\":[],\"usage\":{}}}}}\n\n",
                    "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n",
                    "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"done\"}}}}\n\n",
                    "event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n",
                    "event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{}}}\n\n",
                    "event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
                ),
                initial_usage, final_usage
            );
            let (provider, calls, server) =
                native_stream_fixture(stream, LimitFixtureReply::Success).await;
            let (store, _fixture_factory, tracker, scope, _dir) =
                crate::goal_accounting::tests::fixture().await;
            let pricing = Arc::new(HashMap::from([(
                "primary".to_owned(),
                ["input", "output", "cached_input", "cache_write"]
                    .into_iter()
                    .map(|dimension| (format!("requested-model.{dimension}"), 1.0))
                    .collect(),
            )]));
            let factory = RuntimeGoalOperationAccountingFactory::new(
                store.clone() as Arc<dyn GoalTaskRegistry>,
                Arc::clone(&tracker),
                "main",
                Arc::new(ModelProviderGoalUsagePricer::new(pricing)),
            )
            .unwrap();
            let accountant = factory.for_scope(scope.clone());
            accountant
                .admit(GoalOperationRequest::new("primary", "requested-model"))
                .await
                .unwrap();
            GOAL_OPERATION_ACCOUNTING
                .scope(Some(accountant.clone()), async {
                    let observer = NoopObserver;
                    let pacing = PacingConfig::default();
                    let ctx = recovery_test_ctx(&observer, &pacing);
                    let outcome = call_native_limit(&ctx, &provider).await;
                    assert_eq!(outcome.chat_result.unwrap().text.as_deref(), Some("done"));
                    assert_goal_stream_settlement(
                        crate::agent::cost::settle_provider_attempts(&outcome.attempts, Some(1))
                            .await,
                        expected_state,
                    );
                })
                .await;
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            server.abort();
            let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
            assert_eq!(goal.accounting_state, expected_state, "{initial_usage}");
            assert_eq!(
                tracker
                    .get_strict_usage_totals_for_task_with_pricing(scope.task_id())
                    .unwrap()
                    .0,
                expected_tokens
            );
            let next = accountant
                .admit(GoalOperationRequest::new("primary", "requested-model"))
                .await;
            if expected_state == GoalAccountingState::Complete {
                next.unwrap();
                accountant.release_unstarted().await.unwrap();
            } else {
                assert!(next.unwrap_err().to_string().contains("incomplete"));
            }
        }
    }

    #[tokio::test]
    async fn goal_native_thinking_json_requires_complete_input_usage() {
        use crate::goal_accounting::{
            ModelProviderGoalUsagePricer, RuntimeGoalOperationAccountingFactory,
        };
        use std::collections::HashMap;
        use zeroclaw_goal::{accounting::GoalOperationAccountingFactory, task::GoalTaskRegistry};

        for (reply, expected_state) in [
            (
                LimitFixtureReply::JsonUsageMissingInput,
                GoalAccountingState::OutcomeUnknown,
            ),
            (
                LimitFixtureReply::JsonUsageExplicitZero,
                GoalAccountingState::Complete,
            ),
        ] {
            let (provider, calls, server) = native_stream_fixture(String::new(), reply).await;
            let (store, _, tracker, scope, _directory) =
                crate::goal_accounting::tests::fixture().await;
            let rates: HashMap<_, _> = ["input", "output", "cached_input", "cache_write"]
                .into_iter()
                .map(|dimension| (format!("requested-model.{dimension}"), 1.0))
                .collect();
            let pricing = Arc::new(HashMap::from([
                ("primary".to_owned(), rates.clone()),
                ("limit-fixture".to_owned(), rates),
            ]));
            let factory = RuntimeGoalOperationAccountingFactory::new(
                store.clone() as Arc<dyn GoalTaskRegistry>,
                Arc::clone(&tracker),
                "main",
                Arc::new(ModelProviderGoalUsagePricer::new(pricing)),
            )
            .unwrap();
            let accountant = factory.for_scope(scope.clone());
            accountant
                .admit(GoalOperationRequest::new("primary", "requested-model"))
                .await
                .unwrap();
            GOAL_OPERATION_ACCOUNTING
                .scope(Some(accountant.clone()), async {
                    let observer = NoopObserver;
                    let pacing = PacingConfig::default();
                    let ctx = recovery_test_ctx(&observer, &pacing);
                    let messages = [ChatMessage::user("go")];
                    let outcome = call_provider(
                        &ctx,
                        &provider,
                        "primary",
                        "requested-model",
                        "requested-model",
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking: Some(zeroclaw_api::model_provider::NativeThinkingParams {
                                budget_tokens: 1024,
                                display: None,
                            }),
                            thinking_level: None,
                        },
                        None,
                        true,
                        ToolRoundPolicy::Batch,
                        0,
                        None,
                        &std::collections::HashSet::new(),
                    )
                    .await
                    .unwrap();
                    assert_eq!(outcome.chat_result.unwrap().text.as_deref(), Some("done"));
                    assert_eq!(outcome.attempts[0].model(), "requested-model");
                    assert_eq!(outcome.attempts[0].provider_ref(), "limit-fixture");
                    assert_goal_stream_settlement(
                        crate::agent::cost::settle_provider_attempts(&outcome.attempts, Some(1))
                            .await,
                        expected_state,
                    );
                })
                .await;
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            server.abort();
            let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
            assert_eq!(goal.accounting_state, expected_state);
            assert_eq!(
                tracker
                    .get_strict_usage_totals_for_task_with_pricing(scope.task_id())
                    .unwrap()
                    .0,
                6
            );
            let (_, cost, priced) = tracker
                .get_strict_usage_totals_for_task_with_pricing(scope.task_id())
                .unwrap();
            assert!(priced);
            assert!(cost > 0.0);
            let next = accountant
                .admit(GoalOperationRequest::new("primary", "requested-model"))
                .await;
            if expected_state == GoalAccountingState::Complete {
                next.unwrap();
                accountant.release_unstarted().await.unwrap();
            } else {
                assert!(next.is_err());
            }
        }
    }

    async fn check_native_output_limit_cancellation(
        abrupt: bool,
        nested: bool,
        goal: Option<&CapSettlementRecorder>,
    ) {
        let (primary, calls, server) = native_limit_provider("", "", LIMIT_CLOSE, None).await;
        let started = Arc::new(tokio::sync::Notify::new());
        let inner = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "primary".into(),
                    Box::new(primary) as Box<dyn ModelProvider>,
                ),
                (
                    "pending".into(),
                    Box::new(PendingLimitBackup {
                        started: Arc::clone(&started),
                        calls: AtomicUsize::new(0),
                    }),
                ),
            ],
            0,
            0,
        );
        let sibling_calls = Arc::new(AtomicUsize::new(0));
        let provider: Box<dyn ModelProvider> = if nested {
            Box::new(ReliableModelProvider::new(
                "outer",
                vec![
                    ("inner".into(), Box::new(inner)),
                    (
                        "sibling".into(),
                        Box::new(RefusalRescueProvider {
                            non_stream_calls: Arc::clone(&sibling_calls),
                        }),
                    ),
                ],
                0,
                0,
            ))
        } else {
            Box::new(inner)
        };
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let mut ctx = recovery_test_ctx(&observer, &pacing);
        ctx.cancellation_token = Some(&cancellation);
        let workspace = tempfile::tempdir().unwrap();
        let tracker = Arc::new(
            crate::cost::CostTracker::new(
                zeroclaw_config::schema::CostConfig {
                    enabled: true,
                    ..Default::default()
                },
                workspace.path(),
            )
            .unwrap(),
        );
        let pricing = Arc::new(std::collections::HashMap::from([(
            "primary".into(),
            [
                ("requested-model.input", 10.0),
                ("requested-model.cached_input", 20.0),
                ("requested-model.cache_write", 30.0),
                ("requested-model.output", 50.0),
            ]
            .map(|(key, price)| (key.to_owned(), price))
            .into_iter()
            .collect(),
        )]));
        let context = ToolLoopCostTrackingContext::new(tracker, pricing);
        let totals = context.turn_usage.clone();
        let call = TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(context), async {
            let mut call = Box::pin(call_native_limit(&ctx, &*provider));
            tokio::select! {
                result = &mut call => panic!("backup should still be pending: {}", result.chat_result.is_ok()),
                result = tokio::time::timeout(Duration::from_secs(10), started.notified()) => {
                    result.expect("backup request was not started");
                }
            }
            assert_eq!(totals.lock().input_tokens, 0, "the handoff is still pending");
            if abrupt {
                Some(call)
            } else {
                cancellation.cancel();
                let outcome = call.await;
                assert!(is_tool_loop_cancelled(&outcome.chat_result.unwrap_err()));
                assert!(outcome.accepted_route.is_none());
                assert_eq!(outcome.attempts.len(), 2);
                crate::agent::cost::settle_provider_attempts(&outcome.attempts, None)
                    .await
                    .unwrap();
                None
            }
        }).await;
        drop(call);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(sibling_calls.load(Ordering::Relaxed), 0);
        if let Some(recorder) = goal {
            assert_eq!(totals.lock().input_tokens, 0);
            assert!(!workspace.path().join("state/costs.jsonl").exists());
            assert!(recorder.settled.lock().is_empty());
            let source = recorder.abandonment.lock().take().unwrap();
            recorder.settle(source()).await.unwrap();
            {
                let settled = recorder.settled.lock();
                assert_eq!(settled.len(), 1);
                assert_eq!(
                    settled[0].accounting_state,
                    GoalAccountingState::OutcomeUnknown
                );
                assert_eq!(settled[0].events.len(), 1);
                assert_eq!(settled[0].events[0].usage.input_tokens, Some(12));
                assert_eq!(settled[0].events[0].usage.output_tokens, Some(3));
            }
            assert!(!workspace.path().join("state/costs.jsonl").exists());
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
            return;
        }
        let totals = *totals.lock();
        assert_eq!(
            (
                totals.input_tokens,
                totals.output_tokens,
                totals.last_input_tokens
            ),
            (12, 3, 0)
        );
        // Six ordinary input, four read, two written, three output tokens.
        let expected_cost = (6.0 * 10.0 + 4.0 * 20.0 + 2.0 * 30.0 + 3.0 * 50.0) / 1_000_000.0;
        assert!(
            (totals.cost_usd - expected_cost).abs() < 1e-12,
            "{totals:?}"
        );
        let rows =
            std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl")).unwrap();
        assert_eq!(rows.lines().count(), 1);
        let row: zeroclaw_config::cost::types::CostRecord =
            serde_json::from_str(rows.trim()).unwrap();
        assert_eq!(row.usage.model, "requested-model");
        let fresh_ctx = recovery_test_ctx(&observer, &pacing);
        let fresh = tokio::time::timeout(
            Duration::from_secs(10),
            call_native_limit(&fresh_ctx, &*provider),
        )
        .await
        .expect("a fresh turn must select its own route");
        assert_eq!(
            fresh.chat_result.unwrap().text.as_deref(),
            Some("fresh turn recovered"),
        );
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(sibling_calls.load(Ordering::Relaxed), 0);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn streamed_refusal_recovers_without_replay_and_preserves_attempt_usage() {
        let stream_calls = Arc::new(AtomicUsize::new(0));
        let refused_non_stream_calls = Arc::new(AtomicUsize::new(0));
        let rescue_non_stream_calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "test",
            vec![
                (
                    "refusing".to_string(),
                    Box::new(StreamRefusalProvider {
                        stream_calls: Arc::clone(&stream_calls),
                        non_stream_calls: Arc::clone(&refused_non_stream_calls),
                    }) as Box<dyn ModelProvider>,
                ),
                (
                    "rescue".to_string(),
                    Box::new(RefusalRescueProvider {
                        non_stream_calls: Arc::clone(&rescue_non_stream_calls),
                    }) as Box<dyn ModelProvider>,
                ),
            ],
            0,
            0,
        );
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let ctx = TurnCtx {
            observer: &observer,
            provider_name: "requested-provider",
            model: "requested-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
            temperature: Some(0.0),
            approval: None,
            session_prompt_approval_required: true,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            dispatch_drains_goal_root_stop: false,
            on_delta: None,
            event_tx: None,
            hooks: None,
            dedup_exempt_tools: &[],
            pacing: &pacing,
            strict_tool_parsing: false,
            channel: None,
            draft_reasoning: StreamReasoningMode::Status,
            turn_id: "test-turn",
            agent_alias: None,
            parent_agent_alias: None,
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        };

        let (outcome, notice) = zeroclaw_providers::scope_safeguard_fallback(async {
            let outcome = call_provider(
                &ctx,
                &provider,
                "requested-provider",
                "requested-model",
                "requested-model",
                ChatRequest {
                    messages: &[ChatMessage::user("go")],
                    tools: None,
                    thinking_level: zeroclaw_api::current_native_thinking_level(),
                    thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                        .try_with(Clone::clone)
                        .ok()
                        .flatten(),
                },
                None,
                true,
                zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                0,
                None,
                &std::collections::HashSet::new(),
            )
            .await
            .expect("pre-output refusal is recovered by the next candidate");
            (outcome, zeroclaw_providers::take_last_safeguard_fallback())
        })
        .await;

        assert_eq!(
            outcome.chat_result.unwrap().text.as_deref(),
            Some("rescued")
        );
        assert_eq!(stream_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            refused_non_stream_calls.load(Ordering::Relaxed),
            0,
            "the refusing candidate must not receive a replay"
        );
        assert_eq!(rescue_non_stream_calls.load(Ordering::Relaxed), 1);
        assert_eq!(outcome.attempts.len(), 2);
        assert!(
            matches!(
                outcome.attempts[0].outcome(),
                zeroclaw_providers::dispatch::AttemptUsageOutcome::OutcomeUnknown {
                    observed: Some(usage),
                } if usage.input_tokens == Some(7)
                    && usage.output_tokens == Some(3)
                    && usage.cached_input_tokens == Some(1)
            ),
            "attempts: {:#?}",
            outcome.attempts
        );
        assert!(matches!(
            outcome.attempts[1].outcome(),
            zeroclaw_providers::dispatch::AttemptUsageOutcome::Complete(usage)
                if usage.input_tokens == Some(11) && usage.output_tokens == Some(4)
        ));
        assert_eq!(
            outcome
                .attempts
                .iter()
                .filter(|attempt| matches!(
                    attempt.outcome(),
                    zeroclaw_providers::dispatch::AttemptUsageOutcome::OutcomeUnknown {
                        observed: Some(usage),
                    } if usage.input_tokens == Some(7) && usage.output_tokens == Some(3)
                ))
                .count(),
            1,
            "refusal usage must be attached to exactly one physical attempt"
        );

        let notice = notice.expect("successful refusal recovery notice");
        assert_eq!(
            notice.kind,
            zeroclaw_providers::SafeguardFallbackKind::ClientSide
        );
        assert_eq!(notice.requested_model, "requested-model");
        assert_eq!(notice.served_model, "requested-model");
        assert_eq!(notice.category.as_deref(), Some("private-safety-category"));
    }

    #[tokio::test]
    async fn pre_executed_tool_empty_stream_never_replays_request() {
        let provider = PreExecutedToolThenEmptyProvider {
            non_stream_calls: AtomicUsize::new(0),
        };
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let ctx = TurnCtx {
            observer: &observer,
            provider_name: "test-provider",
            model: "test-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
            temperature: Some(0.0),
            approval: None,
            session_prompt_approval_required: true,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            dispatch_drains_goal_root_stop: false,
            on_delta: None,
            event_tx: None,
            hooks: None,
            dedup_exempt_tools: &[],
            pacing: &pacing,
            strict_tool_parsing: false,
            channel: None,
            draft_reasoning: StreamReasoningMode::Status,
            turn_id: "test-turn",
            agent_alias: None,
            parent_agent_alias: None,
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        };

        let error = call_provider(
            &ctx,
            &provider,
            "test-provider",
            "test-model",
            "test-model",
            ChatRequest {
                messages: &[ChatMessage::user("go")],
                tools: None,
                thinking_level: zeroclaw_api::current_native_thinking_level(),
                thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                    .try_with(Clone::clone)
                    .ok()
                    .flatten(),
            },
            None,
            true,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
            0,
            None,
            &std::collections::HashSet::new(),
        )
        .await
        .expect("dispatch returns the provider outcome")
        .chat_result
        .expect_err("provider-executed tool work without final text must fail");

        assert!(error.to_string().contains("provider-executed tools"));
        assert_eq!(
            provider.non_stream_calls.load(Ordering::Relaxed),
            0,
            "replaying after provider-executed tool work could repeat side effects"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn non_stream_cancellation_keeps_prior_rejected_reliable_attempt() {
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".to_string(),
                Box::new(EmptyThenPendingProvider {
                    calls: AtomicUsize::new(0),
                    retry_started: Arc::default(),
                }) as Box<dyn ModelProvider>,
            )],
            1,
            0,
        );
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let cancel_after_retry = cancellation.clone();
        let _cancel = zeroclaw_spawn::spawn!(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_after_retry.cancel();
        });
        let ctx = TurnCtx {
            observer: &observer,
            provider_name: "requested-provider",
            model: "requested-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
            temperature: Some(0.0),
            approval: None,
            session_prompt_approval_required: true,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: Some(&cancellation),
            dispatch_drains_goal_root_stop: false,
            on_delta: None,
            event_tx: None,
            hooks: None,
            dedup_exempt_tools: &[],
            pacing: &pacing,
            strict_tool_parsing: false,
            channel: None,
            draft_reasoning: StreamReasoningMode::Status,
            turn_id: "test-turn",
            agent_alias: None,
            parent_agent_alias: None,
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        };

        let outcome = call_provider(
            &ctx,
            &provider,
            "requested-provider",
            "requested-model",
            "requested-model",
            ChatRequest {
                messages: &[ChatMessage::user("go")],
                tools: None,
                thinking_level: zeroclaw_api::current_native_thinking_level(),
                thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                    .try_with(Clone::clone)
                    .ok()
                    .flatten(),
            },
            None,
            false,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
            0,
            None,
            &std::collections::HashSet::new(),
        )
        .await
        .expect("cancellation remains a provider-call outcome");

        assert!(is_tool_loop_cancelled(
            &outcome.chat_result.expect_err("provider call is cancelled")
        ));
        assert_eq!(outcome.attempts.len(), 1);
        let attempt = &outcome.attempts[0];
        assert_eq!(attempt.provider_ref(), "primary");
        assert_eq!(attempt.model(), "requested-model");
        assert!(matches!(
            attempt.outcome(),
            zeroclaw_providers::dispatch::AttemptUsageOutcome::Complete(usage)
                if usage.input_tokens == Some(10) && usage.output_tokens == Some(5)
        ));
    }

    #[tokio::test]
    async fn non_stream_timeout_keeps_prior_rejected_reliable_attempt() {
        let provider = ReliableModelProvider::new(
            "test",
            vec![(
                "primary".to_string(),
                Box::new(EmptyThenPendingProvider {
                    calls: AtomicUsize::new(0),
                    retry_started: Arc::default(),
                }) as Box<dyn ModelProvider>,
            )],
            1,
            0,
        );
        let observer = NoopObserver;
        let pacing = PacingConfig {
            step_timeout_secs: Some(1),
            ..PacingConfig::default()
        };
        let ctx = TurnCtx {
            observer: &observer,
            provider_name: "requested-provider",
            model: "requested-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
            temperature: Some(0.0),
            approval: None,
            session_prompt_approval_required: true,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            dispatch_drains_goal_root_stop: false,
            on_delta: None,
            event_tx: None,
            hooks: None,
            dedup_exempt_tools: &[],
            pacing: &pacing,
            strict_tool_parsing: false,
            channel: None,
            draft_reasoning: StreamReasoningMode::Status,
            turn_id: "test-turn",
            agent_alias: None,
            parent_agent_alias: None,
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        };

        let outcome = call_provider(
            &ctx,
            &provider,
            "requested-provider",
            "requested-model",
            "requested-model",
            ChatRequest {
                messages: &[ChatMessage::user("go")],
                tools: None,
                thinking_level: zeroclaw_api::current_native_thinking_level(),
                thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                    .try_with(Clone::clone)
                    .ok()
                    .flatten(),
            },
            None,
            false,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
            0,
            None,
            &std::collections::HashSet::new(),
        )
        .await
        .expect("timeout remains a provider-call outcome");

        assert!(
            outcome
                .chat_result
                .expect_err("provider call times out")
                .to_string()
                .contains("step_timeout_secs")
        );
        assert_eq!(outcome.attempts.len(), 2);
        let attempt = &outcome.attempts[0];
        assert_eq!(attempt.provider_ref(), "primary");
        assert_eq!(attempt.model(), "requested-model");
        assert!(matches!(
            attempt.outcome(),
            zeroclaw_providers::dispatch::AttemptUsageOutcome::Complete(usage)
                if usage.input_tokens == Some(10) && usage.output_tokens == Some(5)
        ));
    }

    /// Streams a billed empty answer, then hangs in the non-streaming
    /// recovery that answer triggers.
    struct EmptyStreamThenPendingProvider {
        retry_started: Arc<tokio::sync::Notify>,
    }

    impl Attributable for EmptyStreamThenPendingProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "EmptyStreamThenPendingProvider"
        }
    }

    #[async_trait]
    impl ModelProvider for EmptyStreamThenPendingProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            self.retry_started.notify_one();
            std::future::pending::<Result<ChatResponse>>().await
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            Box::pin(futures_util::stream::iter(vec![
                Ok(StreamEvent::Usage(TokenUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                })),
                Ok(StreamEvent::Final),
            ]))
        }
    }

    /// A billed empty first attempt, then a retry that never returns, under
    /// a tracker whose ledger is the file the test reads back.
    struct DroppedCallFixture {
        provider: ReliableModelProvider,
        streaming: bool,
        retry_started: Arc<tokio::sync::Notify>,
        cost: ToolLoopCostTrackingContext,
        workspace: tempfile::TempDir,
    }

    impl DroppedCallFixture {
        fn new(streaming: bool) -> Self {
            let retry_started = Arc::new(tokio::sync::Notify::new());
            let primary: Box<dyn ModelProvider> = if streaming {
                Box::new(EmptyStreamThenPendingProvider {
                    retry_started: Arc::clone(&retry_started),
                })
            } else {
                Box::new(EmptyThenPendingProvider {
                    calls: AtomicUsize::new(0),
                    retry_started: Arc::clone(&retry_started),
                })
            };
            let provider =
                ReliableModelProvider::new("test", vec![("primary".to_string(), primary)], 1, 0);
            let workspace = tempfile::TempDir::new().expect("tempdir");
            let tracker = Arc::new(
                crate::cost::CostTracker::new(
                    zeroclaw_config::schema::CostConfig::default(),
                    workspace.path(),
                )
                .expect("cost tracker"),
            );
            let cost = ToolLoopCostTrackingContext::new(tracker, Arc::default());
            Self {
                provider,
                streaming,
                retry_started,
                cost,
                workspace,
            }
        }

        /// The call under the turn's cost scope, as the orchestrator runs it.
        async fn call(&self, ctx: &TurnCtx<'_>) -> Result<ProviderCallOutcome> {
            let messages = [ChatMessage::user("go")];
            TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(
                    Some(self.cost.clone()),
                    call_provider(
                        ctx,
                        &self.provider,
                        "requested-provider",
                        "requested-model",
                        "requested-model",
                        ChatRequest {
                            messages: &messages,
                            tools: None,
                            thinking_level: None,
                            thinking: None,
                        },
                        None,
                        self.streaming,
                        ToolRoundPolicy::Batch,
                        0,
                        None,
                        &std::collections::HashSet::new(),
                    ),
                )
                .await
        }

        /// Asserts the ledger holds exactly the billed first attempt, and
        /// that it never became the turn's context-window fill.
        fn assert_only_the_billed_attempt_was_recorded(&self) {
            let ledger =
                std::fs::read_to_string(self.workspace.path().join("state").join("costs.jsonl"))
                    .unwrap_or_default();
            let records: Vec<serde_json::Value> = ledger
                .lines()
                .map(|line| serde_json::from_str(line).expect("ledger record"))
                .collect();
            assert_eq!(records.len(), 1, "{ledger}");
            assert_eq!(records[0]["usage"]["model"], "requested-model", "{ledger}");
            assert_eq!(records[0]["usage"]["input_tokens"], 10, "{ledger}");
            assert_eq!(records[0]["usage"]["output_tokens"], 5, "{ledger}");
            assert_eq!(self.cost.turn_usage.lock().last_input_tokens, 0);
        }
    }

    // The channel orchestrator wraps the whole tool loop in a timeout, outside
    // the cost scope; with no step timeout, it drops `call_provider` mid-call.
    async fn check_outer_timeout_drop(streaming: bool) {
        let fixture = DroppedCallFixture::new(streaming);
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let ctx = recovery_test_ctx(&observer, &pacing);

        let stopped = tokio::time::timeout(Duration::from_secs(1), fixture.call(&ctx)).await;

        assert!(stopped.is_err(), "the outer timeout must drop the call");
        // The permit is stored, so this resolves at once only if the billed
        // attempt returned and the retry started before the timeout fired.
        tokio::time::timeout(Duration::ZERO, fixture.retry_started.notified())
            .await
            .expect("the billed attempt ran before the timeout");
        fixture.assert_only_the_billed_attempt_was_recorded();
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_dropped_by_an_outer_timeout_still_bills_the_retry_it_finished() {
        check_outer_timeout_drop(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_streamed_call_dropped_by_an_outer_timeout_still_bills_the_stream_it_finished() {
        check_outer_timeout_drop(true).await;
    }

    // The orchestrator's cancel select is unbiased, so on an interrupt it can
    // drop the loop before the inner biased select sees the cancel. Biasing
    // this one makes that outcome certain.
    #[tokio::test]
    async fn a_call_dropped_by_an_outer_cancel_still_bills_the_retry_it_finished() {
        let fixture = DroppedCallFixture::new(false);
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let ctx = TurnCtx {
            cancellation_token: Some(&cancellation),
            ..recovery_test_ctx(&observer, &pacing)
        };

        tokio::select! {
            biased;
            () = async {
                // Cancel only once the billed attempt has returned.
                tokio::time::timeout(Duration::from_secs(5), fixture.retry_started.notified())
                    .await
                    .expect("the billed attempt must finish and its retry must start");
                cancellation.cancel();
            } => {}
            _ = fixture.call(&ctx) => panic!("the outer cancel must drop the call"),
        }

        fixture.assert_only_the_billed_attempt_was_recorded();
    }

    #[derive(Default)]
    struct ImageRecoveryPolicyProvider {
        requests: std::sync::Mutex<Vec<(ToolRoundPolicy, bool)>>,
    }

    impl ImageRecoveryPolicyProvider {
        fn record_request(&self, request: ChatRequest<'_>, policy: ToolRoundPolicy) -> bool {
            let has_image =
                zeroclaw_providers::multimodal::count_image_markers(request.messages) > 0;
            self.requests.lock().unwrap().push((policy, has_image));
            has_image
        }
    }

    impl Attributable for ImageRecoveryPolicyProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "image-recovery-policy"
        }
    }

    #[async_trait]
    impl ModelProvider for ImageRecoveryPolicyProvider {
        fn supports_exact_request_replay(&self, _request: ChatRequest<'_>, _model: &str) -> bool {
            true
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!("every request must retain its explicit tool-round policy")
        }

        async fn chat_with_tool_round_policy(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            policy: ToolRoundPolicy,
        ) -> anyhow::Result<ChatResponse> {
            if self.record_request(request, policy) {
                return Err(StreamError::HttpStatus {
                    status: 400,
                    message: "image request rejected".to_string(),
                }
                .into());
            }
            Ok(ChatResponse {
                text: Some("recovered".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }

        fn stream_chat_with_tool_round_policy(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
            policy: ToolRoundPolicy,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            assert!(self.record_request(request, policy));
            Box::pin(futures_util::stream::iter(vec![Err(
                StreamError::HttpStatus {
                    status: 400,
                    message: "image request rejected".to_string(),
                },
            )]))
        }
    }

    #[tokio::test]
    async fn image_recovery_preserves_tool_round_policy_in_both_transports() {
        for streaming in [false, true] {
            for policy in [ToolRoundPolicy::Batch, ToolRoundPolicy::Single] {
                let provider = ImageRecoveryPolicyProvider::default();
                let observer = NoopObserver;
                let pacing = PacingConfig::default();
                let ctx = recovery_test_ctx(&observer, &pacing);
                let original = [ChatMessage::user(
                    "inspect [IMAGE:https://example.test/image.png]",
                )];
                let recovery = [ChatMessage::user("inspect")];
                let outcome = call_provider(
                    &ctx,
                    &provider,
                    "test-provider",
                    "test-model",
                    "test-model",
                    ChatRequest {
                        messages: &original,
                        tools: None,
                        thinking_level: None,
                        thinking: None,
                    },
                    Some(&recovery),
                    streaming,
                    policy,
                    0,
                    None,
                    &std::collections::HashSet::new(),
                )
                .await
                .unwrap();

                assert_eq!(
                    outcome.chat_result.unwrap().text.as_deref(),
                    Some("recovered")
                );
                assert!(outcome.image_recovery_succeeded);
                assert_eq!(
                    *provider.requests.lock().unwrap(),
                    vec![(policy, true), (policy, false)],
                    "streaming={streaming}, policy={policy:?}"
                );
            }
        }
    }

    struct ImageRecoveryStreamProvider {
        non_stream_calls: Arc<AtomicUsize>,
        recovery_succeeds: bool,
        thinking_before_error: bool,
        draft_before_error: bool,
    }

    #[async_trait]
    impl ModelProvider for ImageRecoveryStreamProvider {
        fn supports_exact_request_replay(&self, _request: ChatRequest<'_>, _model: &str) -> bool {
            true
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!("structured chat is used")
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.non_stream_calls.fetch_add(1, Ordering::Relaxed);
            assert_eq!(
                zeroclaw_providers::multimodal::count_image_markers(request.messages),
                usize::from(self.draft_before_error || self.thinking_before_error),
                "activity permits original-request fallback, not image-free recovery"
            );
            if !self.recovery_succeeds {
                anyhow::bail!("recovery failed");
            }
            Ok(ChatResponse {
                text: Some("recovered".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: zeroclaw_providers::traits::StreamOptions,
        ) -> BoxStream<'static, zeroclaw_providers::traits::StreamResult<StreamEvent>> {
            let error = Err(zeroclaw_api::model_provider::StreamError::HttpStatus {
                status: 400,
                message: "request could not be processed".to_string(),
            });
            if self.thinking_before_error {
                Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::ThinkingDelta("working".to_string())),
                    error,
                ]))
            } else if self.draft_before_error {
                Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::TextDelta(
                        zeroclaw_api::model_provider::StreamChunk::delta("draft text"),
                    )),
                    error,
                ]))
            } else {
                Box::pin(futures_util::stream::iter(vec![error]))
            }
        }
    }

    impl Attributable for ImageRecoveryStreamProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "image-recovery-stream"
        }
    }

    struct RejectedStreamingImageThenPendingProvider {
        stream_calls: AtomicUsize,
        recovery_calls: AtomicUsize,
        recovery_started: tokio::sync::Notify,
    }

    #[async_trait]
    impl ModelProvider for RejectedStreamingImageThenPendingProvider {
        fn supports_exact_request_replay(&self, _request: ChatRequest<'_>, _model: &str) -> bool {
            true
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            unreachable!("structured chat is used")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.recovery_calls.fetch_add(1, Ordering::SeqCst);
            self.recovery_started.notify_one();
            std::future::pending().await
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: zeroclaw_providers::traits::StreamOptions,
        ) -> BoxStream<'static, zeroclaw_providers::traits::StreamResult<StreamEvent>> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(futures_util::stream::iter(vec![Err(
                zeroclaw_api::model_provider::StreamError::HttpStatus {
                    status: 400,
                    message: "request could not be processed".to_string(),
                },
            )]))
        }
    }

    impl Attributable for RejectedStreamingImageThenPendingProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "pending-streaming-image-recovery"
        }
    }

    #[tokio::test]
    async fn streaming_image_recovery_preserves_turn_cancellation() {
        let provider = RejectedStreamingImageThenPendingProvider {
            stream_calls: AtomicUsize::new(0),
            recovery_calls: AtomicUsize::new(0),
            recovery_started: tokio::sync::Notify::new(),
        };
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let token = tokio_util::sync::CancellationToken::new();
        let mut ctx = recovery_test_ctx(&observer, &pacing);
        ctx.cancellation_token = Some(&token);
        let original = [ChatMessage::user("[IMAGE:data:image/png;base64,AAAA]")];
        let recovery = [ChatMessage::user("[image removed]")];

        let known_tool_names = std::collections::HashSet::new();
        let call = call_provider(
            &ctx,
            &provider,
            "test-provider",
            "test-model",
            "test-model",
            ChatRequest {
                messages: &original,
                tools: None,
                thinking_level: zeroclaw_api::current_native_thinking_level(),
                thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                    .try_with(Clone::clone)
                    .ok()
                    .flatten(),
            },
            Some(&recovery),
            true,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
            0,
            None,
            &known_tool_names,
        );
        let cancel = async {
            provider.recovery_started.notified().await;
            token.cancel();
        };
        let (outcome, ()) =
            tokio::time::timeout(Duration::from_secs(1), async { tokio::join!(call, cancel) })
                .await
                .expect("cancellation must terminate the pending streaming recovery");
        let outcome = outcome.expect("provider call returns an outcome");

        assert!(is_tool_loop_cancelled(&outcome.chat_result.unwrap_err()));
        assert!(!outcome.image_recovery_succeeded);
        assert_eq!(provider.stream_calls.load(Ordering::SeqCst), 1);
        assert_eq!(provider.recovery_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn message_only_http_400_recovers_once_and_accounts_both_attempts() {
        let provider = ImageRecoveryStreamProvider {
            non_stream_calls: Arc::new(AtomicUsize::new(0)),
            recovery_succeeds: true,
            thinking_before_error: false,
            draft_before_error: false,
        };
        let non_stream_calls = Arc::clone(&provider.non_stream_calls);
        let provider = ReliableModelProvider::new(
            "test",
            vec![("primary".to_string(), Box::new(provider))],
            0,
            1,
        );
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let ctx = recovery_test_ctx(&observer, &pacing);
        let original = [ChatMessage::user(
            "inspect [IMAGE:data:image/png;base64,AAAA]",
        )];
        let recovery = [ChatMessage::user("inspect")];

        let outcome = call_provider(
            &ctx,
            &provider,
            "test-provider",
            "test-model",
            "test-model",
            ChatRequest {
                messages: &original,
                tools: None,
                thinking_level: zeroclaw_api::current_native_thinking_level(),
                thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                    .try_with(Clone::clone)
                    .ok()
                    .flatten(),
            },
            Some(&recovery),
            true,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
            0,
            None,
            &std::collections::HashSet::new(),
        )
        .await
        .expect("provider call completes");

        assert_eq!(
            outcome.chat_result.unwrap().text.as_deref(),
            Some("recovered")
        );
        assert!(outcome.image_recovery_succeeded);
        assert_eq!(outcome.attempts.len(), 2);
        assert_eq!(non_stream_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn failed_recovery_returns_original_400_and_visible_activity_blocks_replay() {
        for thinking_before_error in [false, true] {
            let provider = ImageRecoveryStreamProvider {
                non_stream_calls: Arc::new(AtomicUsize::new(0)),
                recovery_succeeds: false,
                thinking_before_error,
                draft_before_error: false,
            };
            let non_stream_calls = Arc::clone(&provider.non_stream_calls);
            let provider = ReliableModelProvider::new(
                "test",
                vec![("primary".to_string(), Box::new(provider))],
                0,
                1,
            );
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let ctx = recovery_test_ctx(&observer, &pacing);
            let original = [ChatMessage::user("[IMAGE:data:image/png;base64,AAAA]")];
            let recovery = [ChatMessage::user("[image removed]")];

            let outcome = call_provider(
                &ctx,
                &provider,
                "test-provider",
                "test-model",
                "test-model",
                ChatRequest {
                    messages: &original,
                    tools: None,
                    thinking_level: zeroclaw_api::current_native_thinking_level(),
                    thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                        .try_with(Clone::clone)
                        .ok()
                        .flatten(),
                },
                Some(&recovery),
                true,
                zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                0,
                None,
                &std::collections::HashSet::new(),
            )
            .await
            .expect("provider call completes");
            let error = outcome.chat_result.expect_err("request remains failed");
            if thinking_before_error {
                assert_eq!(error.root_cause().to_string(), "recovery failed");
            } else {
                assert!(is_image_recovery_candidate_error(&error));
            }
            assert!(!outcome.image_recovery_succeeded);
            assert_eq!(non_stream_calls.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn context_overflow_bad_request_does_not_omit_images_in_either_transport() {
        struct OverflowProvider {
            requests: std::sync::Mutex<Vec<Vec<ChatMessage>>>,
        }

        impl Attributable for OverflowProvider {
            fn role(&self) -> Role {
                Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
            }

            fn alias(&self) -> &str {
                "context-overflow"
            }
        }

        #[async_trait]
        impl ModelProvider for OverflowProvider {
            fn supports_exact_request_replay(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
            ) -> bool {
                true
            }

            fn supports_streaming(&self) -> bool {
                true
            }

            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> Result<String> {
                unreachable!("structured chat is used")
            }

            async fn chat(
                &self,
                request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> Result<ChatResponse> {
                self.requests
                    .lock()
                    .expect("request lock")
                    .push(request.messages.to_vec());
                Err(zeroclaw_api::model_provider::StreamError::HttpStatus {
                    status: 400,
                    message: "prompt is too long".into(),
                }
                .into())
            }

            fn stream_chat(
                &self,
                request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
                _options: StreamOptions,
            ) -> BoxStream<'static, StreamResult<StreamEvent>> {
                self.requests
                    .lock()
                    .expect("request lock")
                    .push(request.messages.to_vec());
                Box::pin(futures_util::stream::iter(vec![Err(
                    zeroclaw_api::model_provider::StreamError::HttpStatus {
                        status: 400,
                        message: "prompt is too long".into(),
                    },
                )]))
            }
        }

        for streaming in [false, true] {
            let provider = OverflowProvider {
                requests: std::sync::Mutex::new(Vec::new()),
            };
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let ctx = recovery_test_ctx(&observer, &pacing);
            let original = [ChatMessage::user(
                "inspect [IMAGE:data:image/png;base64,AAAA]",
            )];
            let recovery = [ChatMessage::user("inspect")];
            let outcome = call_provider(
                &ctx,
                &provider,
                "context-overflow",
                "test-model",
                "test-model",
                ChatRequest {
                    messages: &original,
                    tools: None,
                    thinking_level: zeroclaw_api::current_native_thinking_level(),
                    thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                        .try_with(Clone::clone)
                        .ok()
                        .flatten(),
                },
                Some(&recovery),
                streaming,
                zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                0,
                None,
                &std::collections::HashSet::new(),
            )
            .await
            .expect("provider call completes");
            let error = outcome
                .chat_result
                .expect_err("context recovery must receive the overflow");
            assert!(zeroclaw_providers::reliable::is_context_window_exceeded(
                &error
            ));
            assert!(!outcome.image_recovery_succeeded);
            let requests = provider.requests.lock().expect("request lock");
            assert_eq!(requests.len(), if streaming { 2 } else { 1 });
            for messages in requests.iter() {
                assert_eq!(messages.len(), original.len());
                assert_eq!(messages[0].role, original[0].role);
                assert_eq!(messages[0].content, original[0].content);
            }
        }
    }

    #[tokio::test]
    async fn image_recovery_draft_only_fallback_preserves_original_request() {
        for committed_output in [false, true] {
            let provider = ImageRecoveryStreamProvider {
                non_stream_calls: Arc::new(AtomicUsize::new(0)),
                recovery_succeeds: true,
                thinking_before_error: false,
                draft_before_error: true,
            };
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let mut ctx = recovery_test_ctx(&observer, &pacing);
            let (draft_tx, mut draft_rx) = tokio::sync::mpsc::channel(16);
            let (event_tx, _event_rx) = tokio::sync::mpsc::channel(16);
            ctx.on_delta = Some(&draft_tx);
            ctx.event_tx = committed_output.then_some(&event_tx);
            let original = [ChatMessage::user("[IMAGE:data:image/png;base64,AAAA]")];
            let recovery = [ChatMessage::user("[image removed]")];

            let outcome = call_provider(
                &ctx,
                &provider,
                "test-provider",
                "test-model",
                "test-model",
                ChatRequest {
                    messages: &original,
                    tools: None,
                    thinking_level: zeroclaw_api::current_native_thinking_level(),
                    thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                        .try_with(Clone::clone)
                        .ok()
                        .flatten(),
                },
                Some(&recovery),
                true,
                zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                0,
                None,
                &std::collections::HashSet::new(),
            )
            .await
            .expect("provider call completes");

            assert!(draft_rx.try_recv().is_ok(), "draft text must be delivered");
            assert!(!outcome.image_recovery_succeeded);
            assert_eq!(
                provider.non_stream_calls.load(Ordering::Relaxed),
                usize::from(!committed_output)
            );
            if committed_output {
                assert!(outcome.chat_result.is_err());
            } else {
                assert_eq!(
                    outcome
                        .chat_result
                        .expect("ordinary fallback succeeds")
                        .text
                        .as_deref(),
                    Some("recovered")
                );
            }
        }
    }
    /// Non-streaming leaf whose every request fails with a fixed error text.
    /// Counts physical requests across both surfaces so a test can catch an
    /// unexpected streaming leg too.
    struct SynthesizedLadderCountingLeaf {
        physical_requests: Arc<AtomicUsize>,
        error_text: &'static str,
    }

    impl Attributable for SynthesizedLadderCountingLeaf {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "SynthesizedLadderCountingLeaf"
        }
    }

    #[async_trait]
    impl ModelProvider for SynthesizedLadderCountingLeaf {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            self.physical_requests.fetch_add(1, Ordering::Relaxed);
            anyhow::bail!("{}", self.error_text)
        }

        fn supports_streaming(&self) -> bool {
            false
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            self.physical_requests.fetch_add(1, Ordering::Relaxed);
            Box::pin(futures_util::stream::iter(vec![Err(
                zeroclaw_providers::traits::StreamError::ModelProvider(self.error_text.to_string()),
            )]))
        }
    }

    /// Router over Reliable over the counting leaf: the production composition
    /// for a resolved reliability domain whose served route is non-streaming.
    fn router_over_reliable(
        leaf: Box<dyn ModelProvider>,
        max_retries: u32,
    ) -> zeroclaw_providers::router::RouterModelProvider {
        let reliable = ReliableModelProvider::new(
            "reliable",
            vec![("leaf".to_string(), leaf)],
            max_retries,
            1,
        );
        zeroclaw_providers::router::RouterModelProvider::new(
            "router-test",
            vec![("reliable".to_string(), Box::new(reliable))],
            vec![],
            "test-model".to_string(),
        )
    }

    #[tokio::test]
    async fn synthesized_stream_auth_failure_walks_ladder_once() {
        let physical_requests = Arc::new(AtomicUsize::new(0));
        let provider = router_over_reliable(
            Box::new(SynthesizedLadderCountingLeaf {
                physical_requests: Arc::clone(&physical_requests),
                error_text: "401 Unauthorized: invalid api key",
            }),
            0,
        );
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let cost_context = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = std::sync::Arc::new(parking_lot::Mutex::new(TurnUsage::default()));
        let ctx = TurnCtx {
            observer: &observer,
            provider_name: "router-test",
            model: "test-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
            temperature: Some(0.0),
            approval: None,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            dispatch_drains_goal_root_stop: false,
            on_delta: None,
            event_tx: None,
            hooks: None,
            dedup_exempt_tools: &[],
            pacing: &pacing,
            strict_tool_parsing: false,
            session_prompt_approval_required: true,
            channel: None,
            draft_reasoning: StreamReasoningMode::Status,
            turn_id: "test-turn",
            agent_alias: None,
            parent_agent_alias: None,
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        };

        let outcome = TOOL_LOOP_TURN_USAGE
            .scope(
                Some(std::sync::Arc::clone(&turn_usage)),
                TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                    Some(cost_context),
                    call_provider(
                        &ctx,
                        &provider,
                        "router-test",
                        "test-model",
                        "test-model",
                        ChatRequest {
                            messages: &[ChatMessage::user("go")],
                            tools: None,
                            thinking_level: zeroclaw_api::current_native_thinking_level(),
                            thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                                .try_with(Clone::clone)
                                .ok()
                                .flatten(),
                        },
                        None,
                        true,
                        zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                        0,
                        None,
                        &std::collections::HashSet::new(),
                    ),
                ),
            )
            .await
            .expect("provider call returns its terminal outcome");

        let auth_error = outcome
            .chat_result
            .expect_err("the persistent 401 must fail the turn");
        assert!(
            auth_error
                .to_string()
                .contains("All model providers/models failed after 1 failure event(s)"),
            "the reliability domain's terminal cause must survive synthesis, got: {auth_error}"
        );
        assert_eq!(
            physical_requests.load(Ordering::Relaxed),
            1,
            "the reliability domain already walked its ladder inside the synthesized \
             call; the runtime must not re-walk it"
        );
        // The typed terminal failure must ride the synthesized stream error's
        // chain: the router boxes the completed call's failure, so the
        // runtime's downcast walks through to the reliability classification
        // instead of seeing only a flat string.
        let terminal_failure = auth_error
            .chain()
            .find_map(|source| {
                source.downcast_ref::<zeroclaw_providers::ReliableProviderTerminalFailure>()
            })
            .expect("the typed terminal failure must survive the synthesized stream");
        assert_eq!(
            terminal_failure.kind(),
            zeroclaw_providers::ReliableProviderTerminalFailureKind::Authentication,
            "the persistent 401 must classify as an authentication failure"
        );
        let projection = crate::agent::turn::outcome::terminal_completion_error_message_in_english(
            &auth_error,
            None,
        )
        .expect("the typed failure must project to auth guidance, not the generic terminal string");
        assert!(
            projection.contains("rejected its credentials"),
            "the authentication projection must be selected by kind, got: {projection}"
        );
    }

    #[tokio::test]
    async fn synthesized_stream_server_failure_walks_ladder_once() {
        let physical_requests = Arc::new(AtomicUsize::new(0));
        let provider = router_over_reliable(
            Box::new(SynthesizedLadderCountingLeaf {
                physical_requests: Arc::clone(&physical_requests),
                // The classifier recognizes status codes in the wire shapes
                // leaves actually surface ("modelprovider error: <code> ...")
                // or as structured reqwest statuses; a bare "503 ..." string
                // is not a promised classification input.
                error_text: "modelprovider error: 503 Service Unavailable",
            }),
            2,
        );
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let cost_context = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = std::sync::Arc::new(parking_lot::Mutex::new(TurnUsage::default()));
        let ctx = TurnCtx {
            observer: &observer,
            provider_name: "router-test",
            model: "test-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
            temperature: Some(0.0),
            approval: None,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            dispatch_drains_goal_root_stop: false,
            on_delta: None,
            event_tx: None,
            hooks: None,
            dedup_exempt_tools: &[],
            pacing: &pacing,
            strict_tool_parsing: false,
            session_prompt_approval_required: true,
            channel: None,
            draft_reasoning: StreamReasoningMode::Status,
            turn_id: "test-turn",
            agent_alias: None,
            parent_agent_alias: None,
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        };

        let outcome = TOOL_LOOP_TURN_USAGE
            .scope(
                Some(std::sync::Arc::clone(&turn_usage)),
                TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                    Some(cost_context),
                    call_provider(
                        &ctx,
                        &provider,
                        "router-test",
                        "test-model",
                        "test-model",
                        ChatRequest {
                            messages: &[ChatMessage::user("go")],
                            tools: None,
                            thinking_level: zeroclaw_api::current_native_thinking_level(),
                            thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                                .try_with(Clone::clone)
                                .ok()
                                .flatten(),
                        },
                        None,
                        true,
                        zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                        0,
                        None,
                        &std::collections::HashSet::new(),
                    ),
                ),
            )
            .await
            .expect("provider call returns its terminal outcome");

        let server_error = outcome
            .chat_result
            .expect_err("the persistent 503 must fail the turn");
        assert!(
            server_error
                .to_string()
                .contains("All model providers/models failed after 3 failure event(s)"),
            "the reliability domain's terminal cause must survive synthesis, got: {server_error}"
        );
        assert_eq!(
            physical_requests.load(Ordering::Relaxed),
            3,
            "retries=2 means the ladder makes 3 physical requests; the runtime must \
             not double them"
        );
        // Same chain requirement on the server-error shape: the typed
        // classification and its projection must survive synthesis.
        let terminal_failure = server_error
            .chain()
            .find_map(|source| {
                source.downcast_ref::<zeroclaw_providers::ReliableProviderTerminalFailure>()
            })
            .expect("the typed terminal failure must survive the synthesized stream");
        assert_eq!(
            terminal_failure.kind(),
            zeroclaw_providers::ReliableProviderTerminalFailureKind::ProviderServer,
            "the persistent 503 must classify as a provider-server failure"
        );
        let projection = crate::agent::turn::outcome::terminal_completion_error_message_in_english(
            &server_error,
            None,
        )
        .expect(
            "the typed failure must project to server guidance, not the generic terminal string",
        );
        assert!(
            projection.contains("returned a server error"),
            "the provider-server projection must be selected by kind, got: {projection}"
        );
    }

    /// Non-streaming leaf that always succeeds: the R4 success control.
    struct SynthesizedSuccessLeaf {
        physical_requests: Arc<AtomicUsize>,
    }

    impl Attributable for SynthesizedSuccessLeaf {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "SynthesizedSuccessLeaf"
        }
    }

    #[async_trait]
    impl ModelProvider for SynthesizedSuccessLeaf {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            self.physical_requests.fetch_add(1, Ordering::Relaxed);
            Ok(ChatResponse {
                text: Some("synthesized ok".to_string()),
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    input_tokens: Some(3),
                    output_tokens: Some(2),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
            })
        }

        fn supports_streaming(&self) -> bool {
            false
        }

        fn stream_chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            self.physical_requests.fetch_add(1, Ordering::Relaxed);
            Box::pin(futures_util::stream::iter(vec![Err(
                zeroclaw_providers::traits::StreamError::ModelProvider(
                    "non-streaming leaf must never be streamed".to_string(),
                ),
            )]))
        }
    }

    /// Streaming leaf that emits a usage event and then fails mid-stream,
    /// before any visible output. Its non-streaming surface recovers.
    struct MidStreamFailingStreamingLeaf {
        physical_requests: Arc<AtomicUsize>,
    }

    impl Attributable for MidStreamFailingStreamingLeaf {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "MidStreamFailingStreamingLeaf"
        }
    }

    #[async_trait]
    impl ModelProvider for MidStreamFailingStreamingLeaf {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> Result<ChatResponse> {
            self.physical_requests.fetch_add(1, Ordering::Relaxed);
            assert_eq!(request.messages.len(), 1);
            assert_eq!(request.messages[0].role, "user");
            assert_eq!(request.messages[0].content, "go");
            Ok(ChatResponse {
                text: Some("recovered via non-streaming fallback".to_string()),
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
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            self.physical_requests.fetch_add(1, Ordering::Relaxed);
            Box::pin(futures_util::stream::iter(vec![
                Ok(StreamEvent::ThinkingDelta("working".into())),
                Ok(StreamEvent::Usage(TokenUsage {
                    input_tokens: Some(1),
                    output_tokens: Some(1),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                })),
                Err(zeroclaw_providers::traits::StreamError::ModelProvider(
                    "503 Service Unavailable".to_string(),
                )),
            ]))
        }
    }

    /// Router over a bare streaming-capable leaf: the composition for the
    /// genuine-streaming-leg controls (no reliability domain involved).
    fn router_over_leaf(
        leaf: Box<dyn ModelProvider>,
    ) -> zeroclaw_providers::router::RouterModelProvider {
        zeroclaw_providers::router::RouterModelProvider::new(
            "router-test",
            vec![("leaf".to_string(), leaf)],
            vec![],
            "test-model".to_string(),
        )
    }

    #[tokio::test]
    async fn synthesized_stream_success_makes_exactly_one_request() {
        // R4 success control: a resolved non-streaming route serves the turn
        // from the single completed call. One physical request proves the
        // fallback branch (whose log line and second request live together)
        // never ran; the synthesized sequence's Final event is pinned at the
        // router surface (router.rs stream_chat_serves_non_streaming_...).
        let physical_requests = Arc::new(AtomicUsize::new(0));
        let provider = router_over_reliable(
            Box::new(SynthesizedSuccessLeaf {
                physical_requests: Arc::clone(&physical_requests),
            }),
            0,
        );
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let cost_context = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = std::sync::Arc::new(parking_lot::Mutex::new(TurnUsage::default()));
        let ctx = TurnCtx {
            observer: &observer,
            provider_name: "router-test",
            model: "test-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
            temperature: Some(0.0),
            approval: None,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            dispatch_drains_goal_root_stop: false,
            on_delta: None,
            event_tx: None,
            hooks: None,
            dedup_exempt_tools: &[],
            pacing: &pacing,
            strict_tool_parsing: false,
            session_prompt_approval_required: true,
            channel: None,
            draft_reasoning: StreamReasoningMode::Status,
            turn_id: "test-turn",
            agent_alias: None,
            parent_agent_alias: None,
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        };

        let outcome = TOOL_LOOP_TURN_USAGE
            .scope(
                Some(std::sync::Arc::clone(&turn_usage)),
                TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                    Some(cost_context),
                    call_provider(
                        &ctx,
                        &provider,
                        "router-test",
                        "test-model",
                        "test-model",
                        ChatRequest {
                            messages: &[ChatMessage::user("go")],
                            tools: None,
                            thinking_level: zeroclaw_api::current_native_thinking_level(),
                            thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                                .try_with(Clone::clone)
                                .ok()
                                .flatten(),
                        },
                        None,
                        true,
                        zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                        0,
                        None,
                        &std::collections::HashSet::new(),
                    ),
                ),
            )
            .await
            .expect("provider call returns its terminal outcome");

        let response = outcome
            .chat_result
            .expect("the synthesized success must complete the turn");
        assert_eq!(response.text.as_deref(), Some("synthesized ok"));
        assert_eq!(
            physical_requests.load(Ordering::Relaxed),
            1,
            "the success control must serve the turn with exactly one physical \
             request: no stream leg, no non-streaming fallback"
        );
    }

    #[tokio::test]
    async fn genuine_streaming_leaf_mid_stream_failure_still_falls_back() {
        // R4 scoping control: a GENUINE streaming leg keeps today's fallback.
        // Hidden thinking and usage are not committed output here. The
        // non-terminal stream error must recover with one
        // non-streaming call: 2 physical requests total. (A bare leaf under
        // the router isolates this from Reliable's stream-resume ledger,
        // which deliberately skips the failed entry on recovery; that shape
        // is pinned by stream_failure_without_fallback_keeps_typed_terminal_
        // cause.)
        let physical_requests = Arc::new(AtomicUsize::new(0));
        let provider = router_over_leaf(Box::new(MidStreamFailingStreamingLeaf {
            physical_requests: Arc::clone(&physical_requests),
        }));
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let cost_context = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = std::sync::Arc::new(parking_lot::Mutex::new(TurnUsage::default()));
        let ctx = TurnCtx {
            observer: &observer,
            provider_name: "router-test",
            model: "test-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
            temperature: Some(0.0),
            approval: None,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            dispatch_drains_goal_root_stop: false,
            on_delta: None,
            event_tx: None,
            hooks: None,
            dedup_exempt_tools: &[],
            pacing: &pacing,
            strict_tool_parsing: false,
            session_prompt_approval_required: true,
            channel: None,
            draft_reasoning: StreamReasoningMode::Status,
            turn_id: "test-turn",
            agent_alias: None,
            parent_agent_alias: None,
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        };

        let outcome = TOOL_LOOP_TURN_USAGE
            .scope(
                Some(std::sync::Arc::clone(&turn_usage)),
                TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                    Some(cost_context),
                    call_provider(
                        &ctx,
                        &provider,
                        "router-test",
                        "test-model",
                        "test-model",
                        ChatRequest {
                            messages: &[ChatMessage::user("go")],
                            tools: None,
                            thinking_level: zeroclaw_api::current_native_thinking_level(),
                            thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                                .try_with(Clone::clone)
                                .ok()
                                .flatten(),
                        },
                        None,
                        true,
                        zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                        0,
                        None,
                        &std::collections::HashSet::new(),
                    ),
                ),
            )
            .await
            .expect("provider call returns its terminal outcome");

        let response = outcome
            .chat_result
            .expect("the pre-output stream failure must fall back and recover");
        assert_eq!(
            response.text.as_deref(),
            Some("recovered via non-streaming fallback"),
            "the recovery must come from the leaf's non-streaming surface"
        );
        assert_eq!(
            physical_requests.load(Ordering::Relaxed),
            2,
            "one genuine stream request + one non-streaming recovery: the \
             fallback must still fire for non-terminal stream errors"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_api::turn_stop::turn_stop;

    #[test]
    fn the_step_timeout_stop_is_typed_and_says_what_it_always_said() {
        let stop = step_timeout_stop(30);
        assert_eq!(stop.code, TurnStopCode::StepTimeout);
        assert_eq!(
            stop.to_string(),
            "LLM inference step timed out after 30s (step_timeout_secs)"
        );
        let err: anyhow::Error = stop.into();
        assert_eq!(
            turn_stop(&err)
                .expect("stop must survive the anyhow hop")
                .code,
            TurnStopCode::StepTimeout
        );
    }

    /// [`tracker_with_spend`] with `[cost.enforcement] mode` set to `mode`
    /// through the live config handle a reload writes.
    fn tracker_with_mode(
        tmp: &tempfile::TempDir,
        spent_usd: f64,
        mode: &str,
    ) -> std::sync::Arc<crate::cost::CostTracker> {
        let tracker = tracker_with_spend(tmp, spent_usd);
        set_mode(&tracker, mode);
        tracker
    }

    fn set_mode(tracker: &crate::cost::CostTracker, mode: &str) {
        let mut config = tracker.config();
        config.enforcement.mode = mode.to_string();
        tracker.update_config(config);
    }

    /// Run the budget gate once in a cost scope for `tracker`.
    fn gate(tracker: std::sync::Arc<crate::cost::CostTracker>) -> Result<()> {
        use crate::agent::cost::{TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext};
        let ctx = ToolLoopCostTrackingContext::new(
            tracker,
            std::sync::Arc::new(crate::agent::cost::ModelProviderPricing::new()),
        );
        TOOL_LOOP_COST_TRACKING_CONTEXT.sync_scope(Some(ctx), enforce_tool_loop_budget)
    }

    /// [`gate`], also returning every log frame emitted meanwhile whose
    /// `current_usd` is `spent_usd`. Each test uses its own spend, so frames
    /// from tests running concurrently are left out.
    fn gate_with_records(
        tracker: std::sync::Arc<crate::cost::CostTracker>,
        spent_usd: f64,
    ) -> (Result<()>, Vec<serde_json::Value>) {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let (tx, mut rx) = tokio::sync::broadcast::channel(256);
        zeroclaw_log::set_broadcast_hook(tx);
        let result = gate(tracker);
        zeroclaw_log::clear_broadcast_hook();
        let mut frames = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(frame) => {
                    if frame["attributes"]["current_usd"]
                        .as_f64()
                        .is_some_and(|usd| (usd - spent_usd).abs() < 1e-9)
                    {
                        frames.push(frame);
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        (result, frames)
    }

    fn frame_with_message<'a>(
        frames: &'a [serde_json::Value],
        needle: &str,
    ) -> Option<&'a serde_json::Value> {
        frames.iter().find(|frame| {
            frame["message"]
                .as_str()
                .is_some_and(|message| message.contains(needle))
        })
    }

    fn assert_budget_stop(result: Result<()>, expected: &str) {
        let err = result.expect_err("the exceeded limit must stop the turn");
        assert_eq!(
            turn_stop(&err).expect("a typed stop").code,
            TurnStopCode::BudgetExhausted
        );
        assert!(err.to_string().contains(expected), "unexpected stop: {err}");
    }

    const WARN_NOTE: &str = "the call proceeds because cost.enforcement.mode is warn";
    const FALLBACK_NOTE: &str = "so the exceeded limit is enforced as block";
    const REJECT: &str = "tool-call loop budget exceeded";

    #[test]
    fn the_default_mode_is_block_and_stops_an_exceeded_shared_limit() {
        // No mode set: the default is `block`, so an exceeded limit stops
        // the turn as it did before the mode was read at all.
        let tmp = tempfile::tempdir().unwrap();
        let (result, frames) = gate_with_records(tracker_with_spend(&tmp, 12.75), 12.75);
        assert_budget_stop(result, "Budget exceeded: $12.7500 of $10.00 Day limit");
        let reject = frame_with_message(&frames, REJECT).unwrap_or_else(|| {
            panic!(
                "no refusal record (capture layer active: {}): {frames:?}",
                zeroclaw_log::__private_test_capture_layer_active()
            )
        });
        assert_eq!(reject["attributes"]["enforcement_mode"], "block");
        assert!(frame_with_message(&frames, WARN_NOTE).is_none());
        assert!(frame_with_message(&frames, FALLBACK_NOTE).is_none());
    }

    #[test]
    fn warn_mode_lets_an_exceeded_shared_limit_through_and_records_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (result, frames) = gate_with_records(tracker_with_mode(&tmp, 10.25, "warn"), 10.25);
        assert!(result.is_ok(), "warn must not stop the turn: {result:?}");
        let note = frame_with_message(&frames, WARN_NOTE).unwrap_or_else(|| {
            panic!(
                "no warn record (capture layer active: {}): {frames:?}",
                zeroclaw_log::__private_test_capture_layer_active()
            )
        });
        assert_eq!(note["severity_text"], "WARN");
        assert_eq!(note["attributes"]["enforcement_mode"], "warn");
        assert!((note["attributes"]["limit_usd"].as_f64().unwrap() - 10.0).abs() < 1e-9);
        assert!(
            frame_with_message(&frames, REJECT).is_none(),
            "a call let through is not a refusal: {frames:?}"
        );
    }

    #[test]
    fn block_mode_stops_an_exceeded_shared_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let (result, frames) = gate_with_records(tracker_with_mode(&tmp, 12.5, "block"), 12.5);
        assert_budget_stop(result, "Budget exceeded: $12.5000 of $10.00 Day limit");
        let reject = frame_with_message(&frames, REJECT).unwrap_or_else(|| {
            panic!(
                "no refusal record (capture layer active: {}): {frames:?}",
                zeroclaw_log::__private_test_capture_layer_active()
            )
        });
        assert_eq!(reject["attributes"]["enforcement_mode"], "block");
        assert!(frame_with_message(&frames, WARN_NOTE).is_none());
        assert!(frame_with_message(&frames, FALLBACK_NOTE).is_none());
    }

    #[test]
    fn route_down_mode_stops_like_block_and_records_that_it_did() {
        let tmp = tempfile::tempdir().unwrap();
        let (result, frames) =
            gate_with_records(tracker_with_mode(&tmp, 10.75, "route_down"), 10.75);
        assert_budget_stop(result, "Budget exceeded: $10.7500 of $10.00 Day limit");
        let note = frame_with_message(&frames, FALLBACK_NOTE).unwrap_or_else(|| {
            panic!(
                "route_down must say it was enforced as block (capture layer active: {}): \
                 {frames:?}",
                zeroclaw_log::__private_test_capture_layer_active()
            )
        });
        assert_eq!(note["severity_text"], "WARN");
        assert_eq!(note["attributes"]["enforcement_mode"], "route_down");
        assert_eq!(note["attributes"]["enforced_as"], "block");
        assert!(frame_with_message(&frames, REJECT).is_some());
        assert!(frame_with_message(&frames, WARN_NOTE).is_none());
    }

    #[test]
    fn an_unrecognised_mode_stops_like_block_and_records_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (result, frames) = gate_with_records(tracker_with_mode(&tmp, 11.25, "Warn"), 11.25);
        assert_budget_stop(result, "Budget exceeded: $11.2500 of $10.00 Day limit");
        let note = frame_with_message(&frames, FALLBACK_NOTE).unwrap_or_else(|| {
            panic!(
                "an unrecognised mode must say it was enforced as block (capture layer \
                 active: {}): {frames:?}",
                zeroclaw_log::__private_test_capture_layer_active()
            )
        });
        assert_eq!(note["attributes"]["enforcement_mode"], "Warn");
        assert!(frame_with_message(&frames, WARN_NOTE).is_none());
    }

    #[test]
    fn the_mode_is_read_from_the_live_config_at_each_check() {
        let tmp = tempfile::tempdir().unwrap();
        let tracker = tracker_with_mode(&tmp, 11.5, "warn");
        assert!(gate(std::sync::Arc::clone(&tracker)).is_ok());
        set_mode(&tracker, "block");
        assert_budget_stop(gate(std::sync::Arc::clone(&tracker)), "Budget exceeded");
        set_mode(&tracker, "warn");
        assert!(gate(tracker).is_ok());
    }

    #[test]
    fn warn_mode_still_stops_a_delegated_agent_at_its_own_ceiling() {
        // $10.5 shared plus $6 of the child's own: the $10 shared limit is
        // exceeded, which `warn` lets through, so only the ceiling decides.
        let tmp = tempfile::tempdir().unwrap();
        let base = tracker_with_mode(&tmp, 10.5, "warn");
        base.record_usage_with_agent(
            crate::cost::types::TokenUsage::new("test/model", 1_000_000, 0, 0, 6.0, 0.0, 0.0),
            Some("child"),
        )
        .unwrap();
        assert_budget_stop(
            gate(std::sync::Arc::new(base.derived_for_agent("child", 5.0))),
            "Budget exceeded for agent `child`: $6.0000 of $5.00 Day daily ceiling",
        );
        assert!(gate(std::sync::Arc::new(base.derived_for_agent("child", 50.0))).is_ok());
        // Without per-agent totals the per-hop ceiling caps the shared total.
        assert_budget_stop(
            gate(std::sync::Arc::new(base.derived_shared_capped(5.0))),
            "Budget exceeded: $16.5000 of $5.00 Day limit",
        );
        assert!(gate(std::sync::Arc::new(base.derived_shared_capped(50.0))).is_ok());
        // `block` stops at the shared limit whatever the ceiling.
        set_mode(&base, "block");
        assert_budget_stop(
            gate(std::sync::Arc::new(base.derived_for_agent("child", 50.0))),
            "Budget exceeded: $16.5000 of $10.00 Day limit",
        );
    }

    /// A tracker with `spent_usd` already recorded against a $10 daily limit
    /// and the default 80% warning threshold.
    fn tracker_with_spend(
        tmp: &tempfile::TempDir,
        spent_usd: f64,
    ) -> std::sync::Arc<crate::cost::CostTracker> {
        let tracker = crate::cost::CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: true,
                daily_limit_usd: 10.0,
                monthly_limit_usd: 1_000.0,
                warn_at_percent: 80,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();
        // 1M input tokens at `spent_usd` per million = `spent_usd`.
        tracker
            .record_usage(crate::cost::types::TokenUsage::new(
                "test/model",
                1_000_000,
                0,
                0,
                spent_usd,
                0.0,
                0.0,
            ))
            .unwrap();
        std::sync::Arc::new(tracker)
    }

    /// Run `announce_budget_warning` `calls` times inside a cost scope for
    /// `tracker` and return every event it sent.
    async fn budget_warnings_for(
        tracker: std::sync::Arc<crate::cost::CostTracker>,
        calls: usize,
    ) -> Vec<zeroclaw_api::agent::TurnEvent> {
        use crate::agent::cost::{TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext};
        let ctx = ToolLoopCostTrackingContext::new(
            tracker,
            std::sync::Arc::new(crate::agent::cost::ModelProviderPricing::new()),
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                let mut sent = false;
                for _ in 0..calls {
                    announce_budget_warning(Some(&tx), &mut sent);
                }
            })
            .await;
        drop(tx);
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        events
    }

    #[tokio::test]
    async fn spend_past_the_warning_threshold_announces_once_per_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let events = budget_warnings_for(tracker_with_spend(&tmp, 8.5), 3).await;
        assert_eq!(events.len(), 1, "one warning per turn, got {events:?}");
        match &events[0] {
            zeroclaw_api::agent::TurnEvent::BudgetWarning {
                current_usd,
                limit_usd,
                period,
            } => {
                assert!((current_usd - 8.5).abs() < 1e-9, "{current_usd}");
                assert!((limit_usd - 10.0).abs() < 1e-9, "{limit_usd}");
                assert_eq!(*period, zeroclaw_api::agent::BudgetWarningPeriod::Day);
            }
            other => panic!("expected BudgetWarning, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_full_event_channel_drops_the_warning_instead_of_waiting() {
        use crate::agent::cost::{TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext};
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolLoopCostTrackingContext::new(
            tracker_with_spend(&tmp, 8.5),
            std::sync::Arc::new(crate::agent::cost::ModelProviderPricing::new()),
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(zeroclaw_api::agent::TurnEvent::Chunk {
            delta: "filler".into(),
        })
        .unwrap();
        // A blocking send would never return here: nobody reads `rx` until
        // after the call. The timeout turns a hang into a failure.
        let mut sent = false;
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(ctx), async {
                announce_budget_warning(Some(&tx), &mut sent);
            }),
        )
        .await
        .expect("announce_budget_warning must not wait on a full channel");
        assert!(matches!(
            rx.try_recv(),
            Ok(zeroclaw_api::agent::TurnEvent::Chunk { .. })
        ));
        assert!(rx.try_recv().is_err(), "the warning is dropped, not queued");
    }

    #[tokio::test]
    async fn spend_below_the_threshold_or_past_the_limit_announces_nothing() {
        let below = tempfile::tempdir().unwrap();
        assert!(
            budget_warnings_for(tracker_with_spend(&below, 7.5), 1)
                .await
                .is_empty()
        );
        // Past the hard limit the stop belongs to `enforce_tool_loop_budget`;
        // a warning there would be noise next to the failed turn.
        let over = tempfile::tempdir().unwrap();
        assert!(
            budget_warnings_for(tracker_with_spend(&over, 10.5), 1)
                .await
                .is_empty()
        );
    }

    #[test]
    fn an_unscoped_turn_has_no_budget_to_exceed() {
        // The budget gate is a no-op outside a cost-tracking scope, so the
        // BudgetExhausted stop is unreachable here — pinned so a future change
        // that makes it fire closed is caught.
        assert!(enforce_tool_loop_budget().is_ok());
    }
}
