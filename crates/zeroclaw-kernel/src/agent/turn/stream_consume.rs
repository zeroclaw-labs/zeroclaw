//! Streaming provider-response consumption for the turn loop.

use super::events::{DraftEvent, StreamDelta};
use super::outcome::{
    StreamCancelledAfterOutput, StreamCancelledWithUsage, StreamInterruptedAfterOutput,
    StreamPreExecutedToolsWithoutFinalResponse, StreamSemanticEmptyCompletion,
};
use super::stream_guard::{StreamTerminalMarkerStripper, StreamTextGuard, StreamThinkTagStripper};
use anyhow::Result;
use futures_util::StreamExt;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroclaw_api::agent::TurnEvent;
use zeroclaw_api::model_provider::StreamError;
use zeroclaw_api::model_provider::StreamEvent;
use zeroclaw_config::schema::StreamReasoningMode;
#[cfg(test)]
use zeroclaw_providers::ChatMessage;
use zeroclaw_providers::{ChatRequest, ModelProvider, ProviderDispatch, ToolCall};

/// Normalizes the visible text of one assistant round before it reaches a
/// client. Drop initial line breaks but preserve indentation. Hold trailing
/// whitespace until the round ends, then discard newline edges. The turn loop
/// owns the separator between visible rounds.
#[derive(Debug, Default)]
struct RoundVisibleText {
    visible_sent: bool,
    trailing: String,
}

impl RoundVisibleText {
    /// Fold one visible delta and return the text to forward. An empty result
    /// means the delta held only edge whitespace so far.
    fn push(&mut self, delta: &str) -> String {
        let mut text = delta;
        if !self.visible_sent && self.trailing.is_empty() {
            // Once indentation is buffered, a later line break is no longer
            // at the start of the round, even if it starts a new chunk.
            text = text.trim_start_matches(['\n', '\r']);
        }
        if text.is_empty() {
            return String::new();
        }
        let end = text.trim_end().len();
        if end == 0 {
            self.trailing.push_str(text);
            return String::new();
        }
        let (head, tail) = text.split_at(end);
        let mut out = std::mem::take(&mut self.trailing);
        out.push_str(head);
        self.visible_sent = true;
        self.trailing.push_str(tail);
        out
    }

    /// Text still held when the round ends. Newline edges are dropped; a
    /// trailing space is word separation that a retried attempt still needs,
    /// so it is forwarded. The turn loop owns the segment separator.
    ///
    /// This runs only when the stream completes. An error either held nothing
    /// (no visible word) or ends the turn after visible output, so a retry
    /// cannot consume a partially held separator.
    fn finish(&mut self) -> String {
        let trailing = std::mem::take(&mut self.trailing);
        if !self.visible_sent {
            return String::new();
        }
        if trailing.contains('\n') || trailing.contains('\r') {
            String::new()
        } else {
            trailing
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("model_provider stream error: {source}")]
pub(crate) struct StreamProviderFailure {
    #[source]
    source: zeroclaw_api::model_provider::StreamError,
    usage: Option<zeroclaw_providers::traits::TokenUsage>,
    replay_safe: bool,
}

pub(crate) fn safe_incomplete_text(
    text: &str,
    guard_tools: Option<&[crate::tools::ToolSpec]>,
    known_tool_names: &std::collections::HashSet<String>,
) -> Option<String> {
    let plain = StreamThinkTagStripper::default().push(text);
    let response = StreamTerminalMarkerStripper::new().push(&plain);
    // Never flush ambiguous fragments from a response without a valid end.
    let released = StreamTextGuard::new(guard_tools, known_tool_names).push(&response)?;
    let cleaned = super::redact::scrub_credentials(&crate::security::scrub(&released));
    (!cleaned.trim().is_empty()).then_some(cleaned)
}

impl StreamProviderFailure {
    pub(crate) fn usage(&self) -> Option<zeroclaw_providers::traits::TokenUsage> {
        self.usage.clone()
    }

    pub(crate) fn replay_safe(&self) -> bool {
        self.replay_safe
    }

    pub(crate) fn is_terminal(&self) -> bool {
        matches!(
            self.source,
            zeroclaw_api::model_provider::StreamError::Terminal(_)
        )
    }
}

#[derive(Debug, Default)]
pub(crate) struct StreamedChatOutcome {
    pub(crate) response_text: String,
    pub(crate) reasoning_content: String,
    pub(crate) tool_calls: Vec<ToolCall>,
    /// True when normalized visible text was forwarded live. Whitespace-only
    /// streaming is not visible output, so the turn loop must not relay it
    /// post-hoc as if it had been withheld.
    pub(crate) forwarded_live_deltas: bool,
    /// Visible text already delivered live on the draft/event sinks. The loop
    /// re-sends only `display_text` beyond this prefix, so narration is neither
    /// duplicated nor truncated when a tool call cuts the live stream short.
    pub(crate) forwarded_visible_text: String,
    pub(crate) suppressed_protocol: bool,
    pub(crate) usage: Option<zeroclaw_providers::traits::TokenUsage>,
    pub(crate) saw_pre_executed_tool_activity: bool,
}

#[derive(Debug, Default)]
pub(super) struct SingleToolRoundViolation {
    pub(super) usage: Option<zeroclaw_providers::traits::TokenUsage>,
}

impl std::fmt::Display for SingleToolRoundViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::i18n::get_required_cli_string(
            "turn-single-tool-rounds-violation",
        ))
    }
}

impl std::error::Error for SingleToolRoundViolation {}

#[cfg(test)]
#[allow(
    clippy::too_many_arguments,
    reason = "Request exposure and protocol recognition need distinct tool projections"
)]
pub(crate) async fn consume_provider_streaming_response(
    model_provider: &dyn ModelProvider,
    messages: &[ChatMessage],
    request_tools: Option<&[crate::tools::ToolSpec]>,
    known_tool_names: &std::collections::HashSet<String>,
    model: &str,
    temperature: impl Into<zeroclaw_api::model_provider::CallSampling> + Send,
    cancellation_token: Option<&CancellationToken>,
    on_delta: Option<&tokio::sync::mpsc::Sender<DraftEvent>>,
    event_tx: Option<&tokio::sync::mpsc::Sender<TurnEvent>>,
    text_tool_calls_disabled: bool,
    draft_reasoning: StreamReasoningMode,
    guard_tools: Option<&[crate::tools::ToolSpec]>,
) -> Result<StreamedChatOutcome> {
    consume_provider_streaming_response_inner(
        model_provider,
        ChatRequest {
            messages,
            tools: request_tools,
            thinking_level: zeroclaw_api::current_native_thinking_level(),
            thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                .try_with(Clone::clone)
                .ok()
                .flatten(),
        },
        model,
        temperature,
        cancellation_token,
        on_delta,
        event_tx,
        text_tool_calls_disabled,
        true,
        None,
        draft_reasoning,
        zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
        guard_tools,
        known_tool_names,
        // Test-only raw path: this wrapper exists so the protocol-buffering
        // tests can assert the unnormalized bytes. It is re-exported only
        // under `#[cfg(test)]`, and no production turn-loop path reaches it.
        // Callers of the turn loop must use `_with_policy`, because the loop's
        // segment separator assumes the normalized copy: raw `"\n\n"` plus
        // that separator would render as a blank line.
        false,
    )
    .await
}

/// Consume one provider round and forward only visible text, normalized for a
/// tool-call boundary. The turn loop adds the separator after parsing the
/// response and deciding whether to execute tools or retry.
#[allow(
    clippy::too_many_arguments,
    reason = "Request exposure and protocol recognition need distinct tool projections"
)]
pub(crate) async fn consume_provider_streaming_response_with_policy(
    model_provider: &dyn ModelProvider,
    request: ChatRequest<'_>,
    model: &str,
    temperature: impl Into<zeroclaw_api::model_provider::CallSampling> + Send,
    cancellation_token: Option<&CancellationToken>,
    on_delta: Option<&tokio::sync::mpsc::Sender<DraftEvent>>,
    event_tx: Option<&tokio::sync::mpsc::Sender<TurnEvent>>,
    text_tool_calls_disabled: bool,
    extract_text_reasoning: bool,
    config: Option<&zeroclaw_config::schema::Config>,
    draft_reasoning: StreamReasoningMode,
    policy: zeroclaw_api::model_provider::ToolRoundPolicy,
    guard_tools: Option<&[crate::tools::ToolSpec]>,
    known_tool_names: &std::collections::HashSet<String>,
) -> Result<StreamedChatOutcome> {
    consume_provider_streaming_response_inner(
        model_provider,
        request,
        model,
        temperature,
        cancellation_token,
        on_delta,
        event_tx,
        text_tool_calls_disabled,
        extract_text_reasoning,
        config,
        draft_reasoning,
        policy,
        guard_tools,
        known_tool_names,
        true,
    )
    .await
}

#[allow(
    clippy::too_many_arguments,
    reason = "Request exposure and protocol recognition need distinct tool projections"
)]
async fn consume_provider_streaming_response_inner(
    model_provider: &dyn ModelProvider,
    request: ChatRequest<'_>,
    model: &str,
    temperature: impl Into<zeroclaw_api::model_provider::CallSampling> + Send,
    cancellation_token: Option<&CancellationToken>,
    on_delta: Option<&tokio::sync::mpsc::Sender<DraftEvent>>,
    event_tx: Option<&tokio::sync::mpsc::Sender<TurnEvent>>,
    text_tool_calls_disabled: bool,
    extract_text_reasoning: bool,
    config: Option<&zeroclaw_config::schema::Config>,
    draft_reasoning: StreamReasoningMode,
    policy: zeroclaw_api::model_provider::ToolRoundPolicy,
    guard_tools: Option<&[crate::tools::ToolSpec]>,
    known_tool_names: &std::collections::HashSet<String>,
    normalize: bool,
) -> Result<StreamedChatOutcome> {
    let request_tools = request.tools;
    // The request is consumed below. Retain only the fact that the
    // conversation could include external work, never arguments or results.
    let may_have_tool_work = request_tools.is_some_and(|tools| !tools.is_empty())
        || guard_tools.is_some_and(|tools| !tools.is_empty())
        || request.messages.iter().any(|message| {
            message.role == "tool"
                || message.is_pruned_tool_exchange_summary()
                || (message.role == "user"
                    && message.content.trim_start().starts_with("[Tool results]"))
        });
    let mut whitespace = normalize.then(RoundVisibleText::default);
    let mut provider_stream = ProviderDispatch::from_ref(model_provider)
        .stream_chat_with_sampling_and_tool_round_policy(
            request,
            model,
            temperature.into(),
            zeroclaw_providers::traits::StreamOptions::new(true),
            policy,
        );
    let mut outcome = StreamedChatOutcome::default();
    let mut delta_sender = on_delta;
    let mut think_stripper = StreamThinkTagStripper::default();
    let mut extraction = zeroclaw_config::provider_registry::TextExtraction {
        reasoning: Some(extract_text_reasoning),
        tool_calls: !text_tool_calls_disabled,
    };
    let mut extraction_model_ref: Option<String> = None;
    let mut marker_stripper = StreamTerminalMarkerStripper::new();
    let mut text_guard = if text_tool_calls_disabled {
        StreamTextGuard::for_strict_text()
    } else {
        StreamTextGuard::new(guard_tools, known_tool_names)
    };
    // Correlates PreExecutedToolCall events with their later results so both
    // TurnEvents share a stable id (FIFO per tool name).
    let mut pre_executed_ids: std::collections::HashMap<
        String,
        std::collections::VecDeque<String>,
    > = std::collections::HashMap::new();
    // Tracks event_tx-visible output only (Chunk/Thinking/pre-executed tool
    // events). Draft (`on_delta`) forwards don't count: drafts are mutable
    // surfaces, so a non-streaming retry after a stream error overwrites
    // rather than duplicates.
    let mut visible_event_output = false;
    let mut replay_blocking_activity = false;
    let mut forwarded_text = String::new();
    let mut delivered_chunk_len = 0;
    let mut delivered_draft = false;

    macro_rules! forward_visible {
        ($text:expr, $count_visible:tt) => {{
            let visible = $text;
            // Empty visible text is not output: a strict-mode marker-only delta
            // (or a trailing flush that stripped a marker) yields an empty
            // string here, and forwarding it would record an empty Chunk as
            // visible output. That would make a later provider error take the
            // StreamInterruptedAfterOutput path and disable the non-streaming
            // fallback even though the user saw no text. Guard so empty text is
            // never counted as visible output.
            if !visible.is_empty() {
                // The raw prefix is recorded for the loop's "already shown"
                // comparison even when normalization withholds every byte of
                // it: only the display is normalized, not the replay bookkeeping.
                if event_tx.is_some() || delta_sender.is_some() {
                    outcome.forwarded_visible_text.push_str(&visible);
                }
                let forwarded = match whitespace.as_mut() {
                    Some(normalizer) => normalizer.push(&visible),
                    None => visible.clone(),
                };
                if !forwarded.is_empty() {
                    if let Some(tx) = event_tx {
                        outcome.forwarded_live_deltas = true;
                        forward_visible!(@count $count_visible, forwarded);
                        if tx
                            .send(TurnEvent::Chunk {
                                delta: forwarded.clone(),
                            })
                            .await
                            .is_ok()
                        {
                            forward_visible!(@delivered $count_visible);
                        }
                    }
                    if let Some(tx) = delta_sender {
                        outcome.forwarded_live_deltas = true;
                        if tx.send(StreamDelta::Text(forwarded)).await.is_err() {
                            delta_sender = None;
                        } else {
                            forward_visible!(@draft $count_visible);
                        }
                    }
                }
            }
        }};
        (@count true, $visible:ident) => {{
            visible_event_output = true;
            forwarded_text.push_str(&$visible);
        }};
        (@count false, $visible:ident) => {{}};
        (@delivered true) => {{ delivered_chunk_len = forwarded_text.len(); }};
        (@delivered false) => {{}};
        (@draft true) => {{ delivered_draft = true; }};
        (@draft false) => {{}};
    }

    loop {
        let next_chunk = if let Some(token) = cancellation_token {
            tokio::select! {
                () = token.cancelled() => {
                    // Cancel after visible streamed text: persist-worthy,
                    // exactly like the pre-consolidation engine's
                    // committed-partial-on-cancel.
                    if forwarded_text.is_empty() {
                        return Err(StreamCancelledWithUsage::new(outcome.usage).into());
                    }
                    return Err(StreamCancelledAfterOutput::with_usage(
                        forwarded_text,
                        outcome.usage,
                    )
                    .into());
                }
                chunk = provider_stream.next() => chunk,
            }
        } else {
            provider_stream.next().await
        };

        let Some(event_result) = next_chunk else {
            break;
        };

        // Reliable selects its stream before forwarding the first event. Use
        // that exact candidate's model policy, not the primary's settings.
        if let Some(config) = config
            && let Some(route) = zeroclaw_providers::dispatch::current_provisional_provider_route()
        {
            let model_ref = route.selection_ref().unwrap_or(route.provider_ref());
            if extraction_model_ref.as_deref() != Some(model_ref) {
                extraction = zeroclaw_api::TEXT_EXTRACTION_RESOLVER
                    .try_with(|resolver| resolver.as_ref().map(|resolve| resolve(model_ref)))
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| config.model_text_extraction(model_ref));
                extraction_model_ref = Some(model_ref.to_owned());
            }
        }
        let text_tool_calls_disabled = !extraction.tool_calls;
        let event = match event_result {
            Ok(event) => event,
            Err(StreamError::AnthropicIncomplete(incomplete)) => {
                let usage = incomplete.output_limit_usage().cloned();
                let recovery_eligible = incomplete.recovery_eligible;
                let err = StreamError::AnthropicIncomplete(incomplete);
                if delivered_chunk_len != 0 {
                    forwarded_text.truncate(delivered_chunk_len);
                    let delivered = forwarded_text.as_str();
                    // A fresh protocol guard can withhold text the live stream already sent.
                    let partial_text = if delivered.trim().is_empty() {
                        String::new()
                    } else {
                        super::redact::scrub_credentials(&crate::security::scrub(delivered))
                    };
                    let message = err.to_string();
                    let cause = zeroclaw_providers::ReliableProviderTerminalFailure::from_error(
                        &anyhow::Error::msg(message.clone()),
                    )
                    .with_terminal_cause(anyhow::Error::new(err));
                    return Err(StreamInterruptedAfterOutput {
                        check_tool_effects: may_have_tool_work
                            || outcome.saw_pre_executed_tool_activity,
                        partial_text,
                        usage,
                        message,
                        cause,
                    }
                    .into());
                }
                let released_text = !outcome.response_text.trim().is_empty();
                // Resolve pending normalizer bytes only for replay. They
                // were not delivered and must not enter the preview or history.
                let had_text = released_text || {
                    let trailing = marker_stripper.push(&think_stripper.finish());
                    !trailing.trim().is_empty() || !marker_stripper.finish().trim().is_empty()
                };
                let replay_safe =
                    recovery_eligible && !replay_blocking_activity && !delivered_draft && !had_text;
                let preview = (!delivered_draft && released_text)
                    .then(|| {
                        safe_incomplete_text(&outcome.response_text, guard_tools, known_tool_names)
                    })
                    .flatten();
                let error = anyhow::Error::new(StreamProviderFailure {
                    source: err,
                    usage,
                    replay_safe,
                });
                return Err(match preview {
                    Some(text) => error.context(super::outcome::NativeIncompletePreview(text)),
                    None => error,
                });
            }
            Err(err) => {
                if policy == zeroclaw_api::model_provider::ToolRoundPolicy::Single
                    && super::tool_specs::exceeds_single_tool_round(
                        outcome.tool_calls.len(),
                        request_tools.is_some_and(|tools| !tools.is_empty()),
                        text_tool_calls_disabled,
                        zeroclaw_providers::response::count_text_tool_calls(
                            &outcome.response_text,
                            zeroclaw_api::TextExtraction {
                                reasoning: Some(false),
                                tool_calls: !text_tool_calls_disabled,
                            },
                        ),
                    )
                {
                    return Err(SingleToolRoundViolation {
                        usage: outcome.usage,
                    }
                    .into());
                }
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_category(::zeroclaw_log::EventCategory::Provider)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": format!("{}", err)})),
                    "model_provider stream emitted an error event"
                );
                let message = format!("model_provider stream error: {err}");
                if visible_event_output {
                    let provider_error = anyhow::Error::msg(message.clone());
                    // Persist only what the consumer actually saw
                    // (`forwarded_text`), never the raw accumulated text —
                    // that includes guard-withheld protocol fragments and
                    // suppression-buffered output nobody received.
                    let mut usage = outcome.usage;
                    if usage.is_none()
                        && let zeroclaw_api::model_provider::StreamError::ModelRefusal(refusal) =
                            &err
                    {
                        usage = refusal.usage.as_deref().cloned();
                    }
                    let cause = zeroclaw_providers::ReliableProviderTerminalFailure::from_error(
                        &provider_error,
                    )
                    .with_terminal_cause(anyhow::Error::new(err));
                    return Err(StreamInterruptedAfterOutput {
                        check_tool_effects: may_have_tool_work
                            || outcome.saw_pre_executed_tool_activity,
                        partial_text: forwarded_text,
                        message,
                        usage,
                        cause,
                    }
                    .into());
                }
                return Err(StreamProviderFailure {
                    source: err,
                    usage: outcome.usage,
                    // Mutable drafts allow the original request's fallback, but
                    // image-free recovery requires no output on either sink.
                    replay_safe: !replay_blocking_activity && !outcome.forwarded_live_deltas,
                }
                .into());
            }
        };
        match event {
            StreamEvent::Final => break,
            StreamEvent::Usage(usage) => {
                outcome.usage = Some(usage);
            }
            StreamEvent::ToolCall(tool_call) => {
                replay_blocking_activity = true;
                outcome.tool_calls.push(tool_call);
            }
            // Transient, human-readable thinking progress. Surfaced via
            // TurnEvent::Thinking (draft forwarding stays gated by the
            // visibility policy). It never enters reasoning_content: the
            // durable signed replay payload arrives separately via
            // StreamEvent::ReasoningFinalized.
            StreamEvent::ThinkingDelta(delta) => {
                if delta.is_empty() {
                    continue;
                }
                replay_blocking_activity = true;
                if draft_reasoning == StreamReasoningMode::Full
                    && let Some(tx) = on_delta
                {
                    let _ = tx.send(StreamDelta::Reasoning(delta.clone())).await;
                }
                if let Some(tx) = event_tx {
                    visible_event_output = true;
                    let _ = tx.send(TurnEvent::Thinking { delta }).await;
                }
            }
            // Durable replay-only finalized reasoning: appended to
            // reasoning_content for history reconstruction and never
            // surfaced as user-visible progress.
            StreamEvent::ReasoningFinalized(payload) => {
                replay_blocking_activity = true;
                outcome.reasoning_content.push_str(&payload);
            }
            // Pre-executed tool events are for observability only: they are
            // relayed as TurnEvents but do not affect the agent's tool
            // dispatch loop.
            StreamEvent::PreExecutedToolCall { name, args } => {
                replay_blocking_activity = true;
                outcome.saw_pre_executed_tool_activity = true;
                let id = Uuid::new_v4().to_string();
                pre_executed_ids
                    .entry(name.clone())
                    .or_default()
                    .push_back(id.clone());
                if let Some(tx) = event_tx {
                    visible_event_output = true;
                    let _ = tx
                        .send(TurnEvent::ToolCall {
                            id,
                            name,
                            args: serde_json::from_str(&args).unwrap_or(serde_json::Value::Null),
                        })
                        .await;
                }
            }
            StreamEvent::PreExecutedToolResult { name, output } => {
                replay_blocking_activity = true;
                outcome.saw_pre_executed_tool_activity = true;
                let id = pre_executed_ids
                    .get_mut(&name)
                    .and_then(|ids| ids.pop_front())
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                if let Some(tx) = event_tx {
                    visible_event_output = true;
                    let _ = tx
                        .send(TurnEvent::ToolResult {
                            id,
                            name,
                            output,
                            artifact: None,
                        })
                        .await;
                }
            }
            StreamEvent::TextDelta(chunk) => {
                if let Some(reasoning) = chunk.reasoning.as_deref()
                    && !reasoning.is_empty()
                {
                    // Legacy readable-reasoning path (providers that stream
                    // unsigned reasoning text in the chunk): accumulated for
                    // history and surfaced per the visibility policy. The
                    // signed Anthropic replay payload never travels here —
                    // providers must use StreamEvent::ReasoningFinalized for
                    // that.
                    outcome.reasoning_content.push_str(reasoning);
                    if draft_reasoning == StreamReasoningMode::Full
                        && let Some(tx) = on_delta
                    {
                        let _ = tx.send(StreamDelta::Reasoning(reasoning.to_string())).await;
                    }
                    // Thinking is surfaced as its own TurnEvent variant; it
                    // must never reach the Chunk/draft text surfaces.
                    if let Some(tx) = event_tx {
                        visible_event_output = true;
                        let _ = tx
                            .send(TurnEvent::Thinking {
                                delta: reasoning.to_string(),
                            })
                            .await;
                    }
                }

                if chunk.delta.is_empty() {
                    continue;
                }

                let sanitized_delta = if extraction.reasoning != Some(false) {
                    think_stripper.push(&chunk.delta)
                } else {
                    chunk.delta.clone()
                };
                if sanitized_delta.is_empty() {
                    continue;
                }

                // First pass through the marker stripper to strip terminal markers
                let stripped = marker_stripper.push(&sanitized_delta);

                // Append the stripped text to response_text (single accumulation path)
                outcome.response_text.push_str(&stripped);

                if text_tool_calls_disabled {
                    forward_visible!(stripped, true);
                    continue;
                }

                let Some(forward_text) = text_guard.push(&stripped) else {
                    continue;
                };

                forward_visible!(forward_text, true);
            }
        }
    }

    // Process trailing delta from think stripper through marker stripper
    let text_tool_calls_disabled = !extraction.tool_calls;
    let trailing_delta = think_stripper.finish();
    if !trailing_delta.is_empty() {
        let trailing_stripped = marker_stripper.push(&trailing_delta);
        outcome.response_text.push_str(&trailing_stripped);
        if text_tool_calls_disabled {
            forward_visible!(trailing_stripped, false);
        } else if let Some(forward_text) = text_guard.push(&trailing_stripped) {
            forward_visible!(forward_text, false);
        }
    }

    // Flush any remaining terminal markers held by the marker stripper
    let remaining = marker_stripper.finish();
    if !remaining.is_empty() {
        outcome.response_text.push_str(&remaining);
        if text_tool_calls_disabled {
            forward_visible!(remaining, false);
        } else if let Some(forward_text) = text_guard.push(&remaining) {
            forward_visible!(forward_text, false);
        }
    }

    if let Some(forward_text) = text_guard.finish_with_context(&outcome.response_text) {
        forward_visible!(forward_text, false);
    }
    if let Some(normalizer) = whitespace.as_mut() {
        let tail = normalizer.finish();
        if !tail.is_empty() {
            // The raw delta that held this whitespace was already recorded in
            // `forwarded_visible_text`; forward only the display copy so the
            // replay prefix is not double-counted.
            if let Some(tx) = event_tx {
                outcome.forwarded_live_deltas = true;
                forwarded_text.push_str(&tail);
                let _ = tx
                    .send(TurnEvent::Chunk {
                        delta: tail.clone(),
                    })
                    .await;
            }
            if let Some(tx) = delta_sender {
                outcome.forwarded_live_deltas = true;
                if tx.send(StreamDelta::Text(tail)).await.is_err() {
                    delta_sender = None;
                }
            }
        }
    }
    // Final forward may null delta_sender on send failure; mark it read.
    let _ = delta_sender;
    outcome.suppressed_protocol = text_guard.suppressed_protocol();
    if text_guard.suppressed_protocol()
        && let Some(diagnostic) = text_guard.suppression()
    {
        // Attributes carry only the detector and the candidate offset so a
        // false positive can be diagnosed without logging the withheld text.
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_category(::zeroclaw_log::EventCategory::Agent)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(serde_json::json!({
                    "detector": diagnostic.detector,
                    "candidate_offset": diagnostic.candidate_offset,
                })),
            "streaming text guard suppressed protocol candidate"
        );
    }

    if outcome.response_text.trim().is_empty() && outcome.tool_calls.is_empty() {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_category(::zeroclaw_log::EventCategory::Provider)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "has_reasoning": !outcome.reasoning_content.trim().is_empty(),
                    "protocol_suppressed": outcome.suppressed_protocol,
                })),
            "model_provider stream completed without final text or tool calls"
        );
        if outcome.saw_pre_executed_tool_activity {
            return Err(StreamPreExecutedToolsWithoutFinalResponse {
                usage: outcome.usage,
            }
            .into());
        }
        return Err(StreamSemanticEmptyCompletion {
            usage: outcome.usage,
        }
        .into());
    }

    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use futures_util::stream::BoxStream;
    use zeroclaw_api::model_provider::StreamChunk;
    use zeroclaw_providers::ToolCall;
    use zeroclaw_providers::traits::{
        ChatResponse, ProviderCapabilities, StreamOptions, StreamResult, TokenUsage,
    };

    struct ToolThenTextProvider;
    struct WhitespaceThenToolProvider;

    struct EmptyStreamProvider;
    struct ReasoningProvider;

    struct CancelAfterUsageProvider {
        cancellation: CancellationToken,
        cancel_after_visible_output: bool,
    }

    impl ::zeroclaw_api::attribution::Attributable for ToolThenTextProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "ToolThenTextProvider"
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for EmptyStreamProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "EmptyStreamProvider"
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for ReasoningProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "ReasoningProvider"
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for CancelAfterUsageProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "CancelAfterUsageProvider"
        }
    }

    #[async_trait]
    impl ModelProvider for ToolThenTextProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                native_tool_calling: true,
                vision: false,
                prompt_caching: false,
                extended_thinking: false,
            }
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
            anyhow::bail!("unused")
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
            _options: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            let tool_call = ToolCall {
                id: "call_1".to_string(),
                name: "noop".to_string(),
                arguments: "{}".to_string(),
                extra_content: None,
            };
            Box::pin(futures_util::stream::iter(vec![
                Ok(StreamEvent::TextDelta(StreamChunk::delta("Let me "))),
                Ok(StreamEvent::ToolCall(tool_call)),
                Ok(StreamEvent::TextDelta(StreamChunk::delta(
                    "check the count.",
                ))),
                Ok(StreamEvent::Final),
            ]))
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for WhitespaceThenToolProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "WhitespaceThenToolProvider"
        }
    }

    #[async_trait]
    impl ModelProvider for WhitespaceThenToolProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                native_tool_calling: true,
                vision: false,
                prompt_caching: false,
                extended_thinking: false,
            }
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
            anyhow::bail!("unused")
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
            _options: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            let tool_call = ToolCall {
                id: "call_1".to_string(),
                name: "noop".to_string(),
                arguments: "{}".to_string(),
                extra_content: None,
            };
            Box::pin(futures_util::stream::iter(vec![
                Ok(StreamEvent::TextDelta(StreamChunk::delta("\n\n  "))),
                Ok(StreamEvent::ToolCall(tool_call)),
                Ok(StreamEvent::Final),
            ]))
        }
    }

    #[async_trait]
    impl ModelProvider for EmptyStreamProvider {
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
            anyhow::bail!("unused")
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
            Box::pin(futures_util::stream::iter(vec![Ok(StreamEvent::Final)]))
        }
    }

    #[async_trait]
    impl ModelProvider for ReasoningProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                native_tool_calling: false,
                vision: false,
                prompt_caching: false,
                extended_thinking: true,
            }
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
            anyhow::bail!("unused")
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
                Ok(StreamEvent::TextDelta(StreamChunk {
                    delta: "answer<eom>".to_string(),
                    reasoning: Some("private <eom>".to_string()),
                    is_final: false,
                    token_count: 0,
                })),
                Ok(StreamEvent::Final),
            ]))
        }
    }

    /// Emits the post-repair Anthropic pair: a durable signed replay payload
    /// plus a transient readable delta, in that order, then text.
    struct ThinkingSplitProvider;

    impl ::zeroclaw_api::attribution::Attributable for ThinkingSplitProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "ThinkingSplitProvider"
        }
    }

    #[async_trait]
    impl ModelProvider for ThinkingSplitProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                native_tool_calling: false,
                vision: false,
                prompt_caching: false,
                extended_thinking: true,
            }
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
            anyhow::bail!("unused")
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
                Ok(StreamEvent::ReasoningFinalized(
                    r#"{"thinking":"secret reasoning","signature":"SIG"}"#.to_string(),
                )),
                Ok(StreamEvent::ThinkingDelta("readable progress".to_string())),
                Ok(StreamEvent::TextDelta(StreamChunk::delta("answer"))),
                Ok(StreamEvent::Final),
            ]))
        }
    }

    #[async_trait]
    impl ModelProvider for CancelAfterUsageProvider {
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
            anyhow::bail!("unused")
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
            let cancellation = self.cancellation.clone();
            let cancel_after_visible_output = self.cancel_after_visible_output;
            Box::pin(futures_util::stream::unfold(0_u8, move |state| {
                let cancellation = cancellation.clone();
                async move {
                    match state {
                        0 => Some((
                            Ok(StreamEvent::Usage(TokenUsage {
                                input_tokens: Some(10),
                                output_tokens: Some(5),
                                cached_input_tokens: None,
                                cache_creation_input_tokens: None,
                                ..Default::default()
                            })),
                            1,
                        )),
                        1 => {
                            if cancel_after_visible_output {
                                return Some((
                                    Ok(StreamEvent::TextDelta(StreamChunk::delta("visible"))),
                                    2,
                                ));
                            }
                            cancellation.cancel();
                            std::future::pending::<()>().await;
                            None
                        }
                        2 => {
                            std::future::pending::<()>().await;
                            None
                        }
                        _ => None,
                    }
                }
            }))
        }
    }

    #[tokio::test]
    async fn forwards_text_deltas_emitted_after_a_native_tool_call() {
        let provider = ToolThenTextProvider;
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(16);

        let outcome = consume_provider_streaming_response(
            &provider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            None,
            None,
            Some(&event_tx),
            false,
            StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("stream consume should succeed");
        drop(event_tx);

        let mut forwarded = String::new();
        while let Some(event) = event_rx.recv().await {
            if let TurnEvent::Chunk { delta } = event {
                forwarded.push_str(&delta);
            }
        }

        assert_eq!(outcome.tool_calls.len(), 1);
        assert!(
            forwarded.contains("check the count."),
            "narration emitted after the native tool call must be forwarded live; forwarded={forwarded:?}"
        );
    }

    #[tokio::test]
    async fn rejects_completed_stream_without_text_or_tool_calls() {
        let err = consume_provider_streaming_response(
            &EmptyStreamProvider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            None,
            None,
            None,
            false,
            StreamReasoningMode::Status,
            None,
        )
        .await
        .expect_err("a semantically empty stream must not complete successfully");

        assert_eq!(
            err.to_string(),
            "provider stream completed without final text or tool calls"
        );
    }

    #[tokio::test]
    async fn cancellation_after_reported_usage_preserves_rejected_usage() {
        let cancellation = CancellationToken::new();
        let provider = CancelAfterUsageProvider {
            cancellation: cancellation.clone(),
            cancel_after_visible_output: false,
        };

        let error = consume_provider_streaming_response(
            &provider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            Some(&cancellation),
            None,
            None,
            false,
            StreamReasoningMode::Status,
            None,
        )
        .await
        .expect_err("cancellation must interrupt the stream");

        let cancelled = error
            .downcast_ref::<StreamCancelledWithUsage>()
            .expect("pre-output cancellation retains its typed outcome");
        let usage = cancelled
            .usage
            .as_ref()
            .expect("reported usage must survive cancellation");
        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(5));
    }

    #[tokio::test]
    async fn cancellation_after_visible_output_preserves_usage_and_partial_text() {
        let cancellation = CancellationToken::new();
        let provider = CancelAfterUsageProvider {
            cancellation: cancellation.clone(),
            cancel_after_visible_output: true,
        };
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(2);
        let cancel_after_chunk = cancellation.clone();
        let observed_chunk = zeroclaw_spawn::spawn!(async move {
            let event = event_rx.recv().await;
            cancel_after_chunk.cancel();
            event
        });

        let error = consume_provider_streaming_response(
            &provider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            Some(&cancellation),
            None,
            Some(&event_tx),
            false,
            StreamReasoningMode::Status,
            None,
        )
        .await
        .expect_err("cancellation must interrupt the stream");

        let cancelled = error
            .downcast_ref::<StreamCancelledAfterOutput>()
            .expect("visible cancellation keeps its typed partial outcome");
        assert_eq!(cancelled.partial_text, "visible");
        let usage = cancelled
            .usage
            .as_ref()
            .expect("reported usage must survive visible cancellation");
        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(5));
        match observed_chunk.await.expect("chunk observer task must join") {
            Some(TurnEvent::Chunk { delta }) => assert_eq!(delta, "visible"),
            other => panic!("expected one visible text chunk, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn thinking_lifetime_split_keeps_signatures_out_of_visible_events() {
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(16);
        let outcome = consume_provider_streaming_response(
            &ThinkingSplitProvider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            None,
            None,
            Some(&event_tx),
            false,
            StreamReasoningMode::Full,
            None,
        )
        .await
        .expect("stream consume should succeed");
        drop(event_tx);

        // Durable payload retained byte-for-byte for replay.
        assert_eq!(
            outcome.reasoning_content,
            r#"{"thinking":"secret reasoning","signature":"SIG"}"#
        );
        assert_eq!(outcome.response_text, "answer");

        let mut thinking_events = Vec::new();
        while let Some(event) = event_rx.recv().await {
            if let TurnEvent::Thinking { delta } = event {
                thinking_events.push(delta);
            }
        }
        assert_eq!(
            thinking_events,
            vec!["readable progress"],
            "only the transient delta is user-visible thinking"
        );
        assert!(
            !thinking_events
                .iter()
                .any(|delta| delta.contains("SIG") || delta.contains("signature")),
            "the signed replay payload must never reach TurnEvent::Thinking"
        );
    }

    #[tokio::test]
    async fn thinking_deltas_forward_to_drafts_only_in_full_mode() {
        // Full mode: the readable delta is forwarded to drafts.
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);
        consume_provider_streaming_response(
            &ThinkingSplitProvider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            None,
            Some(&delta_tx),
            None,
            false,
            StreamReasoningMode::Full,
            None,
        )
        .await
        .expect("stream consume should succeed");
        drop(delta_tx);
        let deltas: Vec<_> = std::iter::from_fn(|| delta_rx.try_recv().ok()).collect();
        assert!(deltas.iter().any(
            |delta| matches!(delta, StreamDelta::Reasoning(text) if text == "readable progress")
        ));

        // Status mode (default): no reasoning in drafts.
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);
        consume_provider_streaming_response(
            &ThinkingSplitProvider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            None,
            Some(&delta_tx),
            None,
            false,
            StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("stream consume should succeed");
        drop(delta_tx);
        while let Some(delta) = delta_rx.recv().await {
            assert!(
                !matches!(delta, StreamDelta::Reasoning(_)),
                "status mode must not expose reasoning deltas"
            );
        }
    }

    #[tokio::test]
    async fn reasoning_status_mode_keeps_reasoning_out_of_draft_deltas() {
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);
        let outcome = consume_provider_streaming_response(
            &ReasoningProvider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            None,
            Some(&delta_tx),
            None,
            false,
            StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("stream consume should succeed");
        drop(delta_tx);

        assert_eq!(outcome.reasoning_content, "private <eom>");
        while let Some(delta) = delta_rx.recv().await {
            assert!(
                !matches!(delta, StreamDelta::Reasoning(_)),
                "status mode must not expose raw reasoning"
            );
        }
    }

    #[tokio::test]
    async fn reasoning_full_mode_keeps_raw_reasoning_separate_from_terminal_markers() {
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);
        let outcome = consume_provider_streaming_response(
            &ReasoningProvider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            None,
            Some(&delta_tx),
            None,
            false,
            StreamReasoningMode::Full,
            None,
        )
        .await
        .expect("stream consume should succeed");
        drop(delta_tx);

        let deltas: Vec<_> = std::iter::from_fn(|| delta_rx.try_recv().ok()).collect();
        assert_eq!(outcome.reasoning_content, "private <eom>");
        assert_eq!(outcome.response_text, "answer");
        assert!(deltas.iter().any(|delta| matches!(
            delta,
            StreamDelta::Reasoning(text) if text == "private <eom>"
        )));
        assert!(
            deltas
                .iter()
                .any(|delta| matches!(delta, StreamDelta::Text(text) if text == "answer"))
        );
    }

    #[tokio::test]
    async fn reasoning_off_mode_emits_no_reasoning_draft_delta() {
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);
        consume_provider_streaming_response(
            &ReasoningProvider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            None,
            Some(&delta_tx),
            None,
            false,
            StreamReasoningMode::Off,
            None,
        )
        .await
        .expect("stream consume should succeed");
        drop(delta_tx);

        while let Some(delta) = delta_rx.recv().await {
            assert!(
                !matches!(delta, StreamDelta::Reasoning(_)),
                "off mode must not expose raw reasoning"
            );
        }
    }

    struct MarkerTestProvider {
        text_sequence: Vec<&'static str>,
        captured_tool_names: std::sync::Mutex<Vec<String>>,
    }

    impl MarkerTestProvider {
        fn with_text_sequence(texts: Vec<&'static str>) -> Self {
            Self {
                text_sequence: texts,
                captured_tool_names: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for MarkerTestProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "MarkerTestProvider"
        }
    }

    #[async_trait]
    impl ModelProvider for MarkerTestProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                native_tool_calling: true,
                vision: false,
                prompt_caching: false,
                extended_thinking: false,
            }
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
            anyhow::bail!("unused")
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn supports_streaming_tool_events(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            *self.captured_tool_names.lock().unwrap() = request
                .tools
                .unwrap_or(&[])
                .iter()
                .map(|spec| spec.name.clone())
                .collect();
            let events: Vec<StreamResult<StreamEvent>> = self
                .text_sequence
                .iter()
                .map(|text| Ok(StreamEvent::TextDelta(StreamChunk::delta(*text))))
                .chain(std::iter::once(Ok(StreamEvent::Final)))
                .collect();
            Box::pin(futures_util::stream::iter(events))
        }
    }

    #[tokio::test]
    async fn deferred_builtin_streaming_call_is_suppressed_without_exposing_its_schema() {
        let provider = MarkerTestProvider::with_text_sequence(vec![
            "{\"name\":\"cal",
            "endar\",\"arguments\":{}}",
        ]);
        let exposed = vec![crate::tools::ToolSpec::new(
            "tool_search",
            "search",
            serde_json::json!({"type": "object"}),
        )];
        let mut callable = exposed.clone();
        callable.push(crate::tools::ToolSpec::new(
            "calendar",
            "events",
            serde_json::json!({"type": "object"}),
        ));
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel(16);
        let outcome = consume_provider_streaming_response(
            &provider,
            &[ChatMessage::user("go")],
            Some(&exposed),
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            None,
            Some(&delta_tx),
            Some(&event_tx),
            false,
            StreamReasoningMode::Status,
            Some(&callable),
        )
        .await
        .unwrap();
        assert_eq!(
            *provider.captured_tool_names.lock().unwrap(),
            vec!["tool_search"]
        );
        assert!(outcome.suppressed_protocol);
        assert_eq!(
            outcome.response_text,
            "{\"name\":\"calendar\",\"arguments\":{}}"
        );
        assert!(outcome.forwarded_visible_text.is_empty());
        assert!(
            !std::iter::from_fn(|| event_rx.try_recv().ok())
                .any(|event| matches!(event, TurnEvent::Chunk { .. }))
        );
        assert!(
            !std::iter::from_fn(|| delta_rx.try_recv().ok())
                .any(|delta| matches!(delta, StreamDelta::Text(_)))
        );
    }

    #[tokio::test]
    async fn strips_terminal_marker_same_chunk() {
        let provider = MarkerTestProvider::with_text_sequence(vec!["Summary<eom>"]);

        let outcome = consume_provider_streaming_response(
            &provider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            None,
            None,
            None,
            false,
            StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("stream consume should succeed");

        // Critical: response_text should NOT contain the marker
        assert_eq!(
            outcome.response_text, "Summary",
            "terminal marker <eom> should be stripped from response_text"
        );
    }

    #[tokio::test]
    async fn strips_terminal_marker_with_text_tool_extraction_disabled() {
        let provider = MarkerTestProvider::with_text_sequence(vec!["Summary<eom>"]);

        let outcome = consume_provider_streaming_response(
            &provider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            None,
            None,
            None,
            true, // text_tool_calls_disabled = true
            StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("stream consume should succeed");

        // Terminal cleanup is independent of tool extraction.
        assert_eq!(
            outcome.response_text, "Summary",
            "terminal marker <eom> should be stripped even in text_tool_calls_disabled mode"
        );
    }

    #[tokio::test]
    async fn text_extraction_switches_independently_control_streamed_text() {
        let tools = [crate::tools::ToolSpec::new(
            "shell",
            "shell",
            serde_json::json!({"type": "object"}),
        )];
        let messages = [ChatMessage::user("go")];
        for reasoning in [false, true] {
            for tool_calls in [false, true] {
                let provider = MarkerTestProvider::with_text_sequence(vec![
                    "<thi",
                    "nk>reasoning</think>Answer\n",
                    "<tool_call>{\"name\":\"shell\",\"arguments\":{}}</tool_call>",
                ]);
                let (delta_tx, _delta_rx) = tokio::sync::mpsc::channel(16);
                let outcome = consume_provider_streaming_response_with_policy(
                    &provider,
                    ChatRequest::new(&messages).with_tools(&tools),
                    "mock-model",
                    Some(0.0),
                    None,
                    Some(&delta_tx),
                    None,
                    !tool_calls,
                    reasoning,
                    None,
                    StreamReasoningMode::Status,
                    zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
                    Some(&tools),
                    &std::collections::HashSet::new(),
                )
                .await
                .unwrap();
                assert_eq!(outcome.response_text.contains("<think>"), !reasoning);
                assert_eq!(outcome.suppressed_protocol, tool_calls);
                assert_eq!(
                    outcome.forwarded_visible_text.contains("<tool_call>"),
                    !tool_calls
                );
            }
        }
    }

    /// Provider that emits a single marker-only text delta (`<eom>`) and then
    /// a stream error, with no text ever produced. Used to pin the strict-mode
    /// fallback eligibility: a marker-only delta yields empty stripped text,
    /// which must NOT count as visible output.
    struct MarkerOnlyThenErrorProvider;

    impl ::zeroclaw_api::attribution::Attributable for MarkerOnlyThenErrorProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "MarkerOnlyThenErrorProvider"
        }
    }

    #[async_trait]
    impl ModelProvider for MarkerOnlyThenErrorProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                native_tool_calling: true,
                vision: false,
                prompt_caching: false,
                extended_thinking: false,
            }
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
            anyhow::bail!("unused")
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
            _options: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            let events: Vec<StreamResult<StreamEvent>> = vec![
                Ok(StreamEvent::TextDelta(StreamChunk::delta("<eom>"))),
                Err(::zeroclaw_api::model_provider::StreamError::ModelProvider(
                    "provider exploded after marker-only delta".into(),
                )),
            ];
            Box::pin(futures_util::stream::iter(events))
        }
    }

    /// Strict-mode marker-only deltas must not count as visible output: if a
    /// marker-only delta (stripped to empty text) is forwarded as a visible
    /// Chunk, a later provider error turns the failure into
    /// `StreamInterruptedAfterOutput`, which disables the non-streaming
    /// fallback even though the user received no text. The error must instead
    /// surface as a plain error with an empty visible prefix, keeping the
    /// pre-output fallback eligible.
    #[tokio::test]
    async fn strict_marker_only_delta_does_not_disable_fallback_on_provider_error() {
        let provider = MarkerOnlyThenErrorProvider;

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);

        let result = consume_provider_streaming_response(
            &provider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            None,
            None,      // on_delta (draft sink)
            Some(&tx), // event_tx
            true,      // text_tool_calls_disabled = true
            StreamReasoningMode::Status,
            None,
        )
        .await;

        // The event sink must have seen zero Chunks (the marker-only delta was
        // stripped to empty and must not be forwarded).
        drop(tx);
        let mut chunks = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            chunks.push(ev);
        }
        assert!(
            chunks.is_empty(),
            "no Chunk event may be forwarded for a marker-only delta: {chunks:?}"
        );

        // The failure must be a plain error, NOT StreamInterruptedAfterOutput
        // (which would disable the non-streaming fallback despite no visible
        // text). Asserting the error type is not the interruption type is the
        // observable fallback-eligibility signal.
        let err = result.expect_err("provider error must surface");
        assert!(
            err.downcast_ref::<crate::agent::turn::outcome::StreamInterruptedAfterOutput>()
                .is_none(),
            "a marker-only delta followed by a provider error must stay eligible for the \
             non-streaming fallback; got StreamInterruptedAfterOutput instead"
        );
        assert!(
            err.to_string().contains("provider exploded"),
            "the underlying provider error must be surfaced: {err}"
        );
    }

    #[tokio::test]
    async fn strips_fragmented_terminal_marker() {
        let provider = MarkerTestProvider::with_text_sequence(vec!["Summary<", "eom>"]);

        let outcome = consume_provider_streaming_response(
            &provider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            None,
            None,
            None,
            false,
            StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("stream consume should succeed");

        assert_eq!(
            outcome.response_text, "Summary",
            "fragmented terminal marker across chunks should be stripped"
        );
    }

    #[tokio::test]
    async fn strips_stacked_terminal_markers() {
        let provider = MarkerTestProvider::with_text_sequence(vec!["Summary<eom><|eom|>"]);

        let outcome = consume_provider_streaming_response(
            &provider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            None,
            None,
            None,
            false,
            StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("stream consume should succeed");

        assert_eq!(
            outcome.response_text, "Summary",
            "stacked terminal markers should be stripped"
        );
    }

    #[tokio::test]
    async fn preserves_inline_marker_but_strips_terminal() {
        let provider = MarkerTestProvider::with_text_sequence(vec!["Text <eom> inline<eom>"]);

        let outcome = consume_provider_streaming_response(
            &provider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "mock-model",
            Some(0.0),
            None,
            None,
            None,
            false,
            StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("stream consume should succeed");

        // The inline <eom> should be preserved, terminal <eom> stripped
        assert_eq!(
            outcome.response_text, "Text <eom> inline",
            "inline marker should be preserved but terminal marker stripped"
        );
    }

    /// Provider that emits one text delta ending in a terminal marker, then
    /// delays before `Final` so the test can observe whether the answer
    /// streamed live or was buffered until completion.
    struct LiveMarkerTimingProvider;

    impl ::zeroclaw_api::attribution::Attributable for LiveMarkerTimingProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "LiveMarkerTimingProvider"
        }
    }

    #[async_trait]
    impl ModelProvider for LiveMarkerTimingProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                native_tool_calling: true,
                vision: false,
                prompt_caching: false,
                extended_thinking: false,
            }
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
            anyhow::bail!("unused")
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
            _options: StreamOptions,
        ) -> BoxStream<'static, StreamResult<StreamEvent>> {
            // Emit the delta immediately, then pause before Final so the
            // consumer's forwarding timing is observable: if the stripper
            // buffers the whole chunk, no Chunk event is sent until the
            // (delayed) finish path and the test times out.
            Box::pin(futures_util::stream::unfold(0u8, |state| async move {
                match state {
                    0 => Some((
                        Ok(StreamEvent::TextDelta(StreamChunk::delta(
                            "A large answer<eom>",
                        ))),
                        1,
                    )),
                    _ => {
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        Some((Ok(StreamEvent::Final), 2))
                    }
                }
            }))
        }
    }

    #[tokio::test]
    async fn streams_single_marker_chunk_live_before_final() {
        let provider = LiveMarkerTimingProvider;
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(16);

        let handle = zeroclaw_spawn::spawn!(async move {
            consume_provider_streaming_response(
                &provider,
                &[ChatMessage::user("go")],
                None,
                &std::collections::HashSet::new(),
                "mock-model",
                Some(0.0),
                None,
                None,
                Some(&event_tx),
                false,
                StreamReasoningMode::Status,
                None,
            )
            .await
        });

        // The answer must be forwarded as a live Chunk before the provider's
        // Final (which is delayed 500ms). The old stripper held the whole
        // chunk until `finish()` after Final, so nothing arrived in time.
        let chunk = tokio::time::timeout(std::time::Duration::from_millis(200), event_rx.recv())
            .await
            .expect("the answer must stream live before the provider's Final event")
            .expect("event channel remains open");

        match chunk {
            TurnEvent::Chunk { delta } => assert_eq!(
                delta, "A large answer",
                "the live chunk must be the stripped answer, without the terminal marker"
            ),
            other => panic!("expected the stripped answer as a live Chunk, got {other:?}"),
        }

        let outcome = handle
            .await
            .expect("consume task completes")
            .expect("stream consume should succeed");
        assert_eq!(
            outcome.response_text, "A large answer",
            "the final accumulated response strips the terminal marker"
        );
    }

    struct VisibleOutputThenRefusalProvider {
        refusal: zeroclaw_api::model_provider::ModelRefusalError,
    }

    impl ::zeroclaw_api::attribution::Attributable for VisibleOutputThenRefusalProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Anthropic,
                ),
            )
        }

        fn alias(&self) -> &str {
            "VisibleOutputThenRefusalProvider"
        }
    }

    #[async_trait]
    impl ModelProvider for VisibleOutputThenRefusalProvider {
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
            anyhow::bail!("unused")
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
            let refusal = self.refusal.clone();
            Box::pin(futures_util::stream::iter(vec![
                Ok(StreamEvent::TextDelta(StreamChunk::delta(
                    "Visible partial text before refusal",
                ))),
                Err(zeroclaw_api::model_provider::StreamError::ModelRefusal(
                    Box::new(refusal),
                )),
            ]))
        }
    }

    #[tokio::test]
    async fn visible_output_refusal_preserves_usage_and_retains_typed_cause() {
        let refusal_usage = TokenUsage {
            input_tokens: Some(412),
            output_tokens: Some(15),
            cached_input_tokens: Some(50),
            cache_creation_input_tokens: None,
            ..Default::default()
        };
        let provider = VisibleOutputThenRefusalProvider {
            refusal: zeroclaw_api::model_provider::ModelRefusalError {
                requested_model: "claude-sonnet-4-6".to_string(),
                category: Some("hate".to_string()),
                usage: Some(Box::new(refusal_usage)),
                attempted_candidate: None,
                attempted_candidate_index: None,
            },
        };

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
        let result = consume_provider_streaming_response(
            &provider,
            &[ChatMessage::user("go")],
            None,
            &std::collections::HashSet::new(),
            "claude-sonnet-4-6",
            Some(0.0),
            None,
            None,
            Some(&event_tx),
            false,
            StreamReasoningMode::Status,
            None,
        )
        .await;

        let err = result.expect_err("stream must fail with interruption after visible text");
        let interrupted = err
            .downcast_ref::<StreamInterruptedAfterOutput>()
            .expect("must produce StreamInterruptedAfterOutput");
        assert_eq!(
            interrupted.partial_text,
            "Visible partial text before refusal"
        );
        let usage = interrupted
            .usage
            .as_ref()
            .expect("refusal usage must be carried through StreamInterruptedAfterOutput");
        assert_eq!(usage.input_tokens, Some(412));
        assert_eq!(usage.output_tokens, Some(15));
        assert_eq!(usage.cached_input_tokens, Some(50));
        let cause_err = interrupted
            .cause
            .terminal_cause()
            .expect("typed terminal cause must be retained");
        let refusal = cause_err
            .downcast_ref::<zeroclaw_api::model_provider::StreamError>()
            .and_then(|e| match e {
                zeroclaw_api::model_provider::StreamError::ModelRefusal(r) => Some(r),
                _ => None,
            })
            .expect("terminal cause must contain the typed ModelRefusal");
        assert_eq!(refusal.category.as_deref(), Some("hate"));
        assert_eq!(refusal.requested_model, "claude-sonnet-4-6");

        // Drain the event channel and ensure the visible chunk was received before error
        let mut chunks = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::Chunk { delta } = event {
                chunks.push(delta);
            }
        }
        assert_eq!(chunks, vec!["Visible partial text before refusal"]);
    }

    #[test]
    fn round_visible_text_preserves_leading_indentation() {
        let mut text = RoundVisibleText::default();
        assert_eq!(text.push("\n\n"), "");
        assert_eq!(
            text.push("  Checking the registry.  "),
            "  Checking the registry."
        );
        // The held trailing whitespace is internal once the next word arrives.
        assert_eq!(text.push("Next"), "  Next");
    }

    #[test]
    fn round_visible_text_preserves_an_indented_first_line() {
        let mut text = RoundVisibleText::default();
        assert_eq!(text.push("\n\n  indented code"), "  indented code");
    }

    #[test]
    fn round_visible_text_keeps_indentation_independent_of_chunk_boundaries() {
        let input = "\r\n  \n    code";
        for split in 0..=input.len() {
            let mut text = RoundVisibleText::default();
            let mut output = text.push(&input[..split]);
            output.push_str(&text.push(&input[split..]));
            output.push_str(&text.finish());
            assert_eq!(output, "  \n    code", "split at byte {split}");
        }
    }

    #[test]
    fn round_visible_text_drops_whitespace_only_spaces() {
        let mut text = RoundVisibleText::default();
        assert_eq!(text.push("   "), "");
        assert_eq!(text.finish(), "");
    }

    #[test]
    fn round_visible_text_drops_newline_edges() {
        let mut text = RoundVisibleText::default();
        assert_eq!(
            text.push("Checking the registry.\n\n"),
            "Checking the registry."
        );
        assert_eq!(text.finish(), "");
    }

    #[test]
    fn round_visible_text_flushes_a_trailing_space() {
        let mut text = RoundVisibleText::default();
        assert_eq!(text.push("Sure! "), "Sure!");
        assert_eq!(text.finish(), " ");
    }

    #[test]
    fn round_visible_text_emits_nothing_for_a_whitespace_only_round() {
        let mut text = RoundVisibleText::default();
        assert_eq!(text.push("\n\n"), "");
        assert_eq!(text.push("   \n"), "");
        assert_eq!(text.finish(), "");
    }

    #[test]
    fn round_visible_text_preserves_internal_blank_lines() {
        let mut text = RoundVisibleText::default();
        assert_eq!(text.push("Title\n\nBody"), "Title\n\nBody");
    }

    #[test]
    fn round_visible_text_keeps_split_word_spacing() {
        let mut text = RoundVisibleText::default();
        assert_eq!(text.push("Hel"), "Hel");
        // The trailing space is held until the next word proves it is internal.
        assert_eq!(text.push("lo "), "lo");
        assert_eq!(text.push("world"), " world");
    }

    #[tokio::test]
    async fn normalized_tool_round_leaves_the_separator_to_the_turn() {
        let provider = ToolThenTextProvider;
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
        let outcome = consume_provider_streaming_response_with_policy(
            &provider,
            ChatRequest {
                messages: &[ChatMessage::user("go")],
                tools: None,
                thinking: None,
                thinking_level: None,
            },
            "mock-model",
            Some(0.0),
            None,
            None,
            Some(&event_tx),
            false,
            true,
            None,
            StreamReasoningMode::Status,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
            None,
            &std::collections::HashSet::new(),
        )
        .await
        .expect("stream must complete");

        let mut chunks = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::Chunk { delta } = event {
                chunks.push(delta);
            }
        }
        assert_eq!(chunks, vec!["Let me", " check the count."]);
        assert_eq!(outcome.tool_calls.len(), 1);
        assert_eq!(outcome.forwarded_visible_text, "Let me check the count.");
    }

    #[tokio::test]
    async fn normalized_whitespace_only_tool_round_forwards_nothing() {
        let provider = WhitespaceThenToolProvider;
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
        let outcome = consume_provider_streaming_response_with_policy(
            &provider,
            ChatRequest {
                messages: &[ChatMessage::user("go")],
                tools: None,
                thinking: None,
                thinking_level: None,
            },
            "mock-model",
            Some(0.0),
            None,
            None,
            Some(&event_tx),
            false,
            true,
            None,
            StreamReasoningMode::Status,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
            None,
            &std::collections::HashSet::new(),
        )
        .await
        .expect("stream must complete");

        assert!(event_rx.try_recv().is_err(), "no chunk may be forwarded");
        assert_eq!(outcome.tool_calls.len(), 1);
        assert_eq!(outcome.forwarded_visible_text, "\n\n  ");
    }

    #[tokio::test]
    async fn normalized_final_round_drops_edge_whitespace() {
        let provider = MarkerTestProvider::with_text_sequence(vec!["\n\nHello\n\n"]);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
        let outcome = consume_provider_streaming_response_with_policy(
            &provider,
            ChatRequest {
                messages: &[ChatMessage::user("go")],
                tools: None,
                thinking: None,
                thinking_level: None,
            },
            "mock-model",
            Some(0.0),
            None,
            None,
            Some(&event_tx),
            false,
            true,
            None,
            StreamReasoningMode::Status,
            zeroclaw_api::model_provider::ToolRoundPolicy::Batch,
            None,
            &std::collections::HashSet::new(),
        )
        .await
        .expect("stream must complete");

        let mut chunks = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::Chunk { delta } = event {
                chunks.push(delta);
            }
        }
        assert_eq!(chunks, vec!["Hello"]);
        assert!(outcome.tool_calls.is_empty());
    }
}
