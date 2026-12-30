//! The max-iteration exit: when the loop exhausts its iterations, ask the
//! LLM for a tools-free final summary (with step timeout + cancel select)
//! and return it appended to the accumulated display text, or bail.

use super::StreamDelta;
use super::execution::{ModelQueryControl, ModelQueryInterruption, SettledAttemptSummary};
use super::knobs::{LoopKnobs, MaxIterationBehavior};
use super::outcome::ToolLoopCancelled;
use anyhow::Result;
use std::time::Duration;
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;
use zeroclaw_api::agent::TurnEvent;
use zeroclaw_api::turn_stop::{TurnStop, TurnStopCode};
use zeroclaw_config::schema::{Config, MultimodalConfig, PacingConfig, ResolvedContextLimits};
use zeroclaw_providers::multimodal::ImagePreparationPolicy;
use zeroclaw_providers::{ChatMessage, ModelProvider};
use zeroclaw_tool_call_parser::{strip_think_tags, strip_trailing_terminal_markers};

#[derive(Clone, Copy, Debug)]
pub(crate) enum CompletionLimit {
    LocalIterations(usize),
    ExecutionTree,
    LoopDetected,
}

impl CompletionLimit {
    pub(super) fn explanation(self) -> String {
        match self {
            Self::LocalIterations(limit) => {
                format!("Agent exceeded maximum tool iterations ({limit})")
            }
            Self::ExecutionTree => "Agent exhausted the execution-tree iteration budget".into(),
            Self::LoopDetected => "Repeated tool calls were stopped by the loop detector".into(),
        }
    }

    /// The iteration-cap stop, shared by the `ErrorAtCap` exit and the
    /// graceful-summary failure paths so all of them carry one code and one message.
    fn stop(self) -> TurnStop {
        TurnStop::close_out(self.code(), self.explanation())
    }

    fn code(self) -> TurnStopCode {
        match self {
            Self::LoopDetected => TurnStopCode::LoopDetector,
            Self::LocalIterations(_) | Self::ExecutionTree => TurnStopCode::MaxIterations,
        }
    }
}

/// Scrub the full diagnostic before the provider formatter bounds its length.
/// The caller keeps the original error for accounting and stop classification.
pub(super) fn summary_error_for_log(error: &anyhow::Error) -> String {
    zeroclaw_providers::sanitize_api_error(&crate::security::scrub(&error.to_string()))
}

/// Project a finished summary call's settled attempts as `TurnEvent::Usage`
/// so the gateway ledger includes the final-summary billed work. Mirrors
/// `emit_rejected_attempt_usage`, but carries each summary's own `accepted`
/// flag (the accepted leaf is `true`).
pub(crate) async fn emit_summary_attempt_usage(
    event_tx: Option<&Sender<TurnEvent>>,
    summaries: &[SettledAttemptSummary],
) {
    if let Some(tx) = event_tx {
        for summary in summaries {
            let _ = tx
                .send(TurnEvent::Usage {
                    input_tokens: summary.input_tokens,
                    cached_input_tokens: summary.cached_input_tokens,
                    output_tokens: summary.output_tokens,
                    cost_usd: summary.cost_usd,
                    context_token_budget: None,
                    model_context_window: None,
                    provider_ref: summary.provider_ref.clone(),
                    model: summary.model.clone(),
                    accepted_route_model: summary.accepted_route_model.clone(),
                    accepted: summary.accepted,
                    estimated_input_tokens: summary.estimated_input_tokens,
                })
                .await;
        }
    }
}

/// Preserve only an instrumented Goal admission refusal; an enclosing loop
/// still owns its own tool-phase check. Any inner negative evidence wins.
fn preserve_goal_summary_spend_refusal(error: &anyhow::Error, timed_out: bool) -> bool {
    use zeroclaw_goal::accounting::GoalOrdinarySpendRefusal;

    if timed_out
        || !crate::agent::cost::goal_operation_accounting_is_scoped()
        || zeroclaw_api::turn_stop::turn_stop(error)
            .is_none_or(|stop| stop.code != TurnStopCode::BudgetExhausted)
        || crate::agent::cost::accounting_cause(error).is_some()
    {
        return false;
    }
    let mut checked_clean = false;
    if let Some(refusal) = error.downcast_ref::<GoalOrdinarySpendRefusal>() {
        if !refusal.clean_tool_phase() {
            return false;
        }
        checked_clean = true;
    }
    for refusal in error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<GoalOrdinarySpendRefusal>())
    {
        if !refusal.clean_tool_phase() {
            return false;
        }
        checked_clean = true;
    }
    checked_clean
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn finish_after_max_iterations(
    injected_memory_preamble: &mut Option<super::MemoryPreamble>,
    model_provider: &dyn ModelProvider,
    history: &mut Vec<ChatMessage>,
    provider_name: &str,
    model: &str,
    dispatch_model: &str,
    temperature: Option<f64>,
    pacing: &PacingConfig,
    cancellation_token: Option<&CancellationToken>,
    limit: CompletionLimit,
    mut accumulated_display_text: String,
    turn_id: &str,
    knobs: &LoopKnobs,
    event_tx: Option<&Sender<TurnEvent>>,
    on_delta: Option<&Sender<StreamDelta>>,
    mut new_messages_out: Option<&mut Vec<ChatMessage>>,
    config: Option<&Config>,
    multimodal_config: &MultimodalConfig,
    security: Option<&crate::security::SecurityPolicy>,
    hooks: Option<&crate::hooks::HookRunner>,
    mut image_cache: Option<&mut zeroclaw_providers::multimodal::LocalImageCache>,
    provider_image_state: Option<&mut super::ProviderImageState>,
    context_limits_for_route: impl Fn(&str, &str) -> ResolvedContextLimits + Send + Sync,
    crumb_present: &mut bool,
    reported_usage: Option<super::ReportedRequestUsage>,
    observer: &dyn crate::observability::Observer,
    vision_source: Option<super::VisionProviderSource<'_>>,
    // The summary request leaves out older turns' tool rows, as every ordinary
    // request does; it is prepared from that view, before and after each trim.
    tool_context: super::ToolContextRetention<'_>,
    mut native_replies: Option<&mut super::NativeReplyTrace>,
    // A loop note no request has carried yet. It goes out with the summary
    // prompt and, like every loop note, is not saved. The flag says whether the
    // request carried it, since a hook may leave nothing it can join.
    loop_note: Option<(&str, &mut bool)>,
) -> Result<String> {
    let exhaustion = limit.explanation();
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_category(::zeroclaw_log::EventCategory::Agent)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({
                "model": model,
                "limit": format!("{limit:?}"),
                "trace_id": turn_id,
            })),
        "tool_loop_exhausted"
    );

    // ErrorAtCap callers (embedders driving Agent::turn) treat the cap as a
    // control signal: bail instead of spending another LLM call on a summary.
    if knobs.max_iteration_behavior == MaxIterationBehavior::ErrorAtCap {
        return Err(limit.stop().into());
    }

    // Graceful shutdown: ask the LLM for a final summary without tools
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_category(::zeroclaw_log::EventCategory::Agent)
            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
            .with_attrs(::serde_json::json!({"limit": format!("{limit:?}")})),
        "Iteration allowance exhausted, requesting final summary"
    );
    // A cap can stop the loop before its next request assembles system
    // notes, including a repetition advisory from the last tool round.
    super::history_window::normalize_history_with_replies(history, native_replies.as_deref_mut());
    let tool_calls_stripped = crate::agent::history_pruner::strip_orphaned_tool_calls_with_replies(
        history,
        native_replies.as_deref_mut(),
    );
    let tool_messages_removed =
        crate::agent::history_pruner::remove_orphaned_tool_messages_with_replies(
            history,
            native_replies.as_deref_mut(),
        )
        .removed;
    if tool_calls_stripped > 0 || tool_messages_removed > 0 {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "tool_calls_stripped": tool_calls_stripped,
                    "tool_messages_removed": tool_messages_removed,
                })),
            "Sanitised orphaned tool_use/tool_result pairing before graceful shutdown"
        );
    }

    // Resolve against the real latest user turn, before the synthetic summary
    // prompt could hide a fresh image from the vision-capability policy.
    let (vision_provider, degrade_strip_images) =
        super::vision_route::resolve_vision_provider_with_allowed_refs(
            config,
            model_provider,
            history,
            multimodal_config,
            provider_name,
            model,
            dispatch_model,
            security,
            vision_source,
            knobs.provider_attempt_allowlist.as_deref(),
        )
        .await?;
    let (model_provider, provider_name, model, dispatch_model) = match vision_provider.as_ref() {
        Some(route) => (
            route.provider.as_ref(),
            route.provider_name.as_str(),
            route.model.as_str(),
            route.model.as_str(),
        ),
        None => (model_provider, provider_name, model, dispatch_model),
    };
    let closeout_instructions = if matches!(limit, CompletionLimit::LoopDetected) {
        ". Do not retry tools or claim unverified success. Distinguish completed actions with evidence, failed attempts, and pending work. Explain the blocker and the next safe step"
    } else {
        ""
    };
    let summary_prompt = ChatMessage::user(format!(
        "{exhaustion}{closeout_instructions}{}",
        crate::agent::history_trim::MAX_ITERATION_SUMMARY_PROMPT_SUFFIX
    ));
    let summary_prompt_mirror = summary_prompt.clone();

    enum SummaryCall {
        Cancelled,
        TimedOut,
        Done(Result<zeroclaw_providers::ChatResponse>),
    }
    // Collect the summary call's settled attempts so they can be projected
    // as Usage events below: without this the gateway ledger omits the
    // final-summary billed work. Declared outside the call block so the
    // match arms below can read it after the future completes.
    let mut summary_attempts = Vec::new();
    let step_secs = pacing
        .step_timeout_secs
        .filter(|secs| *secs > 0)
        .unwrap_or(0);
    let step_deadline = (step_secs > 0)
        .then(|| tokio::time::Instant::now().checked_add(Duration::from_secs(step_secs)))
        .flatten();
    let foreground = crate::goal_accounting::GoalForegroundContext::current();
    let control = ModelQueryControl {
        deadline: step_deadline,
        cancellation_token,
        foreground_token: None,
        foreground_deadline: None,
        foreground_root: false,
    }
    .with_foreground(foreground.as_ref());
    let summary_timeout_stop = || {
        let detail = if step_deadline.is_some()
            && (control.foreground_root || control.effective_deadline() == step_deadline)
        {
            format!("Final summary LLM call timed out after {step_secs}s (step_timeout_secs)")
        } else {
            "Final summary LLM call timed out at the Goal foreground deadline".to_owned()
        };
        TurnStop::close_out(limit.code(), detail)
    };
    let interrupted_call = |interruption| match interruption {
        ModelQueryInterruption::Cancelled => SummaryCall::Cancelled,
        ModelQueryInterruption::TimedOut => SummaryCall::TimedOut,
    };
    // Estimate of the request actually dispatched (the collapsed view plus the
    // summary prompt), for the display-only fallback below.
    let mut dispatched_estimate = 0u64;
    let summary_call = {
        // Preparation and hooks belong to the same timeout/cancellation scope
        // as dispatch; only a successful summary persists the prompt.
        let preparation = async {
            // Exclude the synthetic prompt so trailing tool-result images
            // remain in the latest run and receive normal image validation.
            let mut messages = super::vision_route::prepare_messages_for_iteration(
                &tool_context.request_view(history, *crumb_present).messages,
                ImagePreparationPolicy::for_turn(multimodal_config, config),
                degrade_strip_images,
                image_cache.as_deref_mut(),
            )
            .await?
            .messages;
            let prepared_message_count = messages.len();
            messages.push(summary_prompt.clone());
            let pre_hook_messages = messages.clone();
            let mut selected_model = model.to_string();
            if let Some(hooks) = hooks.filter(|hooks| !hooks.is_empty())
                && let crate::hooks::HookResult::Cancel(reason) = hooks
                    .run_before_llm_call(&mut messages, &mut selected_model)
                    .await
            {
                anyhow::bail!("LLM call cancelled by hook: {reason}");
            }
            let context_limits = context_limits_for_route(provider_name, &selected_model);
            let trim_budget = super::dispatch_trim_budget(context_limits);
            let token_counter = super::DispatchTokenCounter::for_route(
                reported_usage,
                provider_name,
                &selected_model,
            );
            let suffix_only = messages.len() >= pre_hook_messages.len()
                && messages
                    .iter()
                    .zip(&pre_hook_messages)
                    .all(|(a, b)| a.role == b.role && a.content == b.content);
            // Added after the hook ran, as for an ordinary request, and before
            // the suffix is taken, so a trim rebuilds the request with the note.
            if let Some((note, carried)) = loop_note {
                *carried = super::history_window::append_loop_note(
                    &mut messages,
                    suffix_only.then_some(pre_hook_messages.len()),
                    Some(note),
                );
            }
            let transient_suffix = if suffix_only {
                messages[prepared_message_count..].to_vec()
            } else {
                Vec::new()
            };
            let summary_image_route =
                super::ProviderImageState::route(provider_name, &selected_model);
            let quarantined_image_ids = provider_image_state
                .map(|state| state.quarantined(&summary_image_route))
                .unwrap_or_default();
            if !quarantined_image_ids.is_empty() {
                if !suffix_only {
                    anyhow::bail!(crate::i18n::get_required_cli_string(
                        "turn-context-hook-mutation-unsafe-error",
                    ));
                }
                messages.truncate(prepared_message_count);
                messages = super::suppress_quarantined_provider_images(
                    &messages,
                    &quarantined_image_ids,
                    false,
                );
                messages.extend(transient_suffix.iter().cloned());
            }
            let tokens_before =
                token_counter.count(crate::agent::history::estimate_history_tokens(&messages));
            let mut dropped_messages = 0;
            let mut dropped_turns = 0;
            loop {
                let tokens =
                    token_counter.count(crate::agent::history::estimate_history_tokens(&messages));
                let mut trim = super::surface_oversized_dispatch_if_needed(
                    injected_memory_preamble,
                    history,
                    crumb_present,
                    tokens,
                    trim_budget,
                    native_replies.as_deref_mut(),
                );
                dropped_messages += trim.dropped_messages;
                if trim.outcome == super::PreDispatchOutcome::Trimmed {
                    // Rebuild only an unchanged prefix plus a transient suffix.
                    // Arbitrary hook rewrites cannot be replayed without invoking the hook twice.
                    if !suffix_only {
                        anyhow::bail!(crate::i18n::get_required_cli_string(
                            "turn-context-hook-mutation-unsafe-error",
                        ));
                    }
                    dropped_turns += 1;
                    messages = super::vision_route::prepare_messages_for_iteration(
                        &tool_context.request_view(history, *crumb_present).messages,
                        ImagePreparationPolicy::for_turn(multimodal_config, config),
                        degrade_strip_images,
                        image_cache.as_deref_mut(),
                    )
                    .await?
                    .messages;
                    messages = super::suppress_quarantined_provider_images(
                        &messages,
                        &quarantined_image_ids,
                        false,
                    );
                    messages.extend(transient_suffix.iter().cloned());
                    continue;
                }
                trim.dropped_messages = dropped_messages;
                super::record_dispatch_trim(
                    (provider_name, &selected_model),
                    &trim,
                    dropped_turns,
                    trim_budget,
                    tokens_before,
                    tokens,
                    token_counter.source(),
                );
                let floor = tokens > context_limits.model_context_window as u64;
                let event_budget = if floor {
                    context_limits.model_context_window
                } else {
                    trim_budget
                };
                if dropped_messages > 0 || floor {
                    let source = token_counter.source();
                    let reason = crate::i18n::get_required_cli_string("history-trim-reason-budget");
                    if let Some(tx) = event_tx {
                        let _ = tx
                            .send(TurnEvent::HistoryTrimmed {
                                dropped_messages,
                                dropped_turns,
                                kept_turns: trim.kept_turns,
                                reason: reason.clone(),
                                token_budget: Some(event_budget as u64),
                                tokens_before: Some(tokens_before),
                                tokens_after: Some(tokens),
                                tokens_before_source: Some(source),
                                tokens_after_source: Some(source),
                                unsatisfiable_floor: floor.then_some(true),
                                retained_context: Some(super::retained_context_snapshot(
                                    injected_memory_preamble,
                                    history,
                                    *crumb_present,
                                )),
                            })
                            .await;
                    }
                    observer.record_event(
                        &zeroclaw_api::observability_traits::ObserverEvent::HistoryTrimmed {
                            dropped_messages,
                            kept_turns: trim.kept_turns,
                            reason,
                            channel: None,
                            agent_alias: None,
                            turn_id: None,
                            token_budget: Some(event_budget as u64),
                            tokens_before: Some(tokens_before),
                            tokens_after: Some(tokens),
                            tokens_before_source: Some(source),
                            tokens_after_source: Some(source),
                            unsatisfiable_floor: floor.then_some(true),
                        },
                    );
                }
                if floor {
                    // The summary call is tools-free, so the schemas cost nothing here.
                    return Err(super::context_window_exceeded_error(
                        (provider_name, &selected_model),
                        context_limits,
                        tokens,
                        token_counter.source(),
                        (
                            crate::agent::history::estimate_history_tokens(&messages),
                            crate::agent::history::estimate_system_floor_tokens(&messages),
                            0,
                        ),
                    ));
                }
                break;
            }
            Ok::<_, anyhow::Error>((
                messages,
                selected_model,
                pre_hook_messages.into_iter().next(),
            ))
        };
        let prepared = tokio::select! {
            biased;
            interruption = control.interrupted() => Err(interrupted_call(interruption)),
            result = preparation => result.map_err(|error| SummaryCall::Done(Err(error))),
        };
        match prepared {
            Err(result) => result,
            Ok((mut messages, selected_model, before_hook)) => {
                // A tree reservation can enter summary before the first
                // ordinary dispatch. Check the actual tools-free request
                // after hooks and trimming without changing its protocol.
                if let Some(tails) = super::GoalPromptTails::take(
                    turn_id,
                    history,
                    before_hook.as_slice(),
                    &mut messages,
                )? {
                    tails.restore(
                        history,
                        &mut messages,
                        super::root_goal_turn()
                            && crate::agent::cost::goal_operation_accounting_is_scoped(),
                    )?;
                }
                dispatched_estimate =
                    crate::agent::history::estimate_history_tokens(&messages) as u64;
                let summary_request = zeroclaw_providers::ChatRequest {
                    messages: &messages,
                    // No tools — force a text response.
                    tools: None,
                    thinking_level: zeroclaw_api::current_native_thinking_level(),
                    thinking: zeroclaw_api::NATIVE_THINKING_OVERRIDE
                        .try_with(Clone::clone)
                        .ok()
                        .flatten(),
                };
                let access = crate::agent::turn::execution::ResolvedModelAccess {
                    model_provider,
                    provider_name,
                    model: &selected_model,
                    dispatch_model: if selected_model == model {
                        dispatch_model
                    } else {
                        &selected_model
                    },
                    temperature,
                };
                // The provider race is inside the accounting scope. Goal
                // settlement is awaited even after timeout or cancellation;
                // ordinary turns retain their existing interruption behavior.
                let query = access.run_model_query_controlled(
                    summary_request,
                    &mut summary_attempts,
                    control,
                );
                let result = match &foreground {
                    Some(parent) => parent.with_deadline(step_deadline).scope(query).await,
                    None => query.await,
                };
                match result {
                    // Only a bare interruption is control flow. An interruption
                    // with a settlement error must reach both failure consumers.
                    Err(error) => match error
                        .chain()
                        .next()
                        .and_then(|cause| cause.downcast_ref::<ModelQueryInterruption>())
                    {
                        Some(interruption) => interrupted_call(*interruption),
                        None => SummaryCall::Done(Err(error)),
                    },
                    Ok(response) => SummaryCall::Done(Ok(response)),
                }
            }
        }
    };

    let resp = match summary_call {
        SummaryCall::Cancelled => {
            emit_summary_attempt_usage(event_tx, &summary_attempts).await;
            return Err(ToolLoopCancelled.into());
        }
        SummaryCall::TimedOut => {
            emit_summary_attempt_usage(event_tx, &summary_attempts).await;
            return Err(summary_timeout_stop().into());
        }
        SummaryCall::Done(Err(e)) => {
            emit_summary_attempt_usage(event_tx, &summary_attempts).await;
            let timed_out = e.chain().any(|cause| {
                matches!(
                    cause.downcast_ref::<ModelQueryInterruption>(),
                    Some(ModelQueryInterruption::TimedOut)
                )
            });
            let accounting = crate::agent::cost::accounting_cause(&e)
                .map(|failure| (failure.accounting_state(), failure.has_pending_operation()));
            // A proven Goal spend refusal is an admission result, not a
            // failed summary. Keep its budget stop visible to the Goal owner;
            // the caller adds the turn's tool-phase state before returning it.
            if preserve_goal_summary_spend_refusal(&e, timed_out) {
                return Err(crate::agent::cost::with_visible_context(e, &exhaustion));
            }
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_category(::zeroclaw_log::EventCategory::Provider)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "model": model,
                        "provider": provider_name,
                        "limit": format!("{limit:?}"),
                        "trace_id": turn_id,
                        "error": summary_error_for_log(&e),
                    })),
                "final summary LLM call failed after iteration exhaustion; bailing"
            );
            // The provider error stays the source; the stop rides alongside
            // it so the exit is typed without losing what actually failed.
            let stop = if timed_out {
                summary_timeout_stop()
            } else {
                limit.stop()
            };
            let tagged = zeroclaw_api::turn_stop::tag(
                crate::agent::cost::with_goal_diagnostic_context(e, &exhaustion),
                stop,
            );
            return Err(if let Some((state, pending)) = accounting {
                zeroclaw_goal::accounting::GoalAccountingFailure::with_operation_source(
                    state, pending, tagged,
                )
                .into()
            } else {
                tagged
            });
        }
        SummaryCall::Done(Ok(resp)) => {
            // When the provider omitted `input_tokens` on the accepted
            // summary, carry a display-only estimate of the summary request
            // so the context meter keeps its numerator after the final-summary
            // event. Rejected attempts and accounting stay provider-reported.
            let accepted_estimate = resp
                .usage
                .as_ref()
                .and_then(|u| u.input_tokens)
                .is_none()
                .then_some(dispatched_estimate)
                .filter(|&est| est > 0);
            if let Some(est) = accepted_estimate {
                for summary in &mut summary_attempts {
                    if summary.accepted {
                        summary.estimated_input_tokens = Some(est);
                    }
                }
            }
            emit_summary_attempt_usage(event_tx, &summary_attempts).await;
            resp
        }
    };

    let raw_text = resp.text.unwrap_or_default();
    if raw_text.is_empty() {
        return Err(limit.stop().into());
    }
    // The summary is raw provider text, and emitting it as a chunk makes this
    // a new automatic display sink: ACP renders `agent_message_chunk` live,
    // while gateway and RPC forward the same chunk without another
    // normalization step. Apply the display hygiene the ordinary final
    // response already gets before anything is emitted -- strip hidden think
    // content and trailing terminal markers, then withhold text that looks
    // like an internal tool-protocol envelope. The summary call passes
    // `tools: None`, so the tools-free detector is the matching contract.
    let display_text = strip_trailing_terminal_markers(&strip_think_tags(&raw_text));
    let protocol_suppressed =
        super::protocol_detect::detect_internal_protocol_without_tools(&display_text).is_some();
    if protocol_suppressed {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_category(::zeroclaw_log::EventCategory::Tool)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "model": model,
                    "limit": format!("{limit:?}"),
                    "trace_id": turn_id,
                    "error": "malformed internal tool protocol omitted from max-iteration summary",
                })),
            "max_iteration_summary_protocol_suppressed"
        );
    }
    let display_text = if protocol_suppressed {
        crate::i18n::get_required_cli_string("channel-runtime-malformed-tool-output").to_string()
    } else {
        display_text
    };
    if display_text.trim().is_empty() {
        return Err(limit.stop().into());
    }
    // History and result payloads keep the unmodified provider text; only the
    // display path is normalized, matching the final-response contract.
    history.push(summary_prompt);
    let summary_msg = ChatMessage::assistant(raw_text.clone());
    if let Some(out) = &mut new_messages_out {
        out.push(summary_prompt_mirror);
        if let Some(trace) = native_replies
            && !protocol_suppressed
            && !raw_text.trim().is_empty()
        {
            // The display adds its own stop reason; it is not this row alone.
            let _ = trace.record_reply(history.len(), out.len(), false);
        }
        out.push(summary_msg.clone());
    }
    history.push(summary_msg);
    // Graceful shutdown with a visible reason so the user knows why the
    // agent stopped making progress.
    let stop_reason = match limit {
        CompletionLimit::LocalIterations(max_iterations) => {
            crate::i18n::get_required_cli_string_with_args(
                "turn-max-iterations-reached",
                &[("max_iterations", &max_iterations.to_string())],
            )
        }
        CompletionLimit::ExecutionTree => {
            crate::i18n::get_required_cli_string("turn-execution-tree-budget-reached")
        }
        CompletionLimit::LoopDetected => crate::i18n::get_required_cli_string("turn-loop-detected"),
    };
    let segment = format!("{display_text}\n\n{stop_reason}");
    // This summary is the turn's only visible output on the max-iteration
    // exit path, and it comes from a fresh non-streaming call — there is no
    // live delta a client could have already received, so unlike the normal
    // final-response path this emit needs no live-vs-post-hoc guard. Only the
    // newly-produced segment goes out; `accumulated_display_text` holds
    // narration earlier iterations already streamed, and resending it here
    // would duplicate it in the client.
    super::events::emit_posthoc_turn_chunk(event_tx, &segment).await;
    if let Some(tx) = on_delta {
        let _ = tx.send(StreamDelta::Text(segment.clone())).await;
    }
    accumulated_display_text.push_str(&segment);
    Ok(accumulated_display_text)
}

#[cfg(test)]
mod graceful_summary_metering_tests {
    use super::{CompletionLimit, finish_after_max_iterations};
    use crate::agent::cost::{TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext};
    use crate::agent::turn::{LoopKnobs, StreamDelta};
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
    use zeroclaw_api::model_provider::{
        ChatRequest, ChatResponse, ProviderCapabilities, SemanticEmptyTerminalCompletion,
    };
    use zeroclaw_api::turn_stop::TurnStopCode;
    use zeroclaw_config::schema::{
        CostConfig, MultimodalConfig, PacingConfig, ResolvedContextLimits,
    };
    use zeroclaw_providers::traits::TokenUsage;
    use zeroclaw_providers::{ChatMessage, ModelProvider};

    use super::{Sender, TurnEvent};

    /// Provider stub that counts calls and returns a summary WITH token usage.
    struct CountingUsageProvider {
        calls: Arc<AtomicUsize>,
        delay: Duration,
    }

    #[async_trait]
    impl ModelProvider for CountingUsageProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("wrap-up summary".to_string())
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            assert!(
                request.tools.is_none(),
                "closeout must never dispatch tools"
            );
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            Ok(ChatResponse {
                text: Some("wrap-up summary".to_string()),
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

    impl Attributable for CountingUsageProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            "counting-usage-provider"
        }
    }

    /// Provider that omits `usage` entirely, like llama.cpp and other
    /// local OpenAI-compatible servers.
    struct UsageOmittingProvider;

    #[async_trait]
    impl ModelProvider for UsageOmittingProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("wrap-up summary".to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Ok(ChatResponse {
                text: Some("wrap-up summary".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    impl Attributable for UsageOmittingProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            "usage-omitting-provider"
        }
    }

    #[tokio::test]
    async fn loop_closeout_uses_one_tools_free_summary_with_visible_stop_reason() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = CountingUsageProvider {
            calls: Arc::clone(&calls),
            delay: Duration::ZERO,
        };
        let result = run_summary_with_limit(
            &provider,
            String::new(),
            None,
            None,
            CompletionLimit::LoopDetected,
            None,
        )
        .await
        .expect("loop closes out gracefully");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(result.contains("wrap-up summary"));
        assert!(result.contains(&crate::i18n::get_required_cli_string("turn-loop-detected")));
    }

    #[tokio::test(start_paused = true)]
    async fn summary_timeout_preserves_the_selected_stop_code() {
        for (limit, expected) in [
            (CompletionLimit::LoopDetected, TurnStopCode::LoopDetector),
            (
                CompletionLimit::LocalIterations(2),
                TurnStopCode::MaxIterations,
            ),
            (CompletionLimit::ExecutionTree, TurnStopCode::MaxIterations),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let provider = CountingUsageProvider {
                calls: Arc::clone(&calls),
                delay: Duration::from_secs(2),
            };
            let error =
                run_summary_with_limit(&provider, String::new(), None, None, limit, Some(1))
                    .await
                    .expect_err("summary should time out");
            let stop = zeroclaw_api::turn_stop::turn_stop(&error).expect("typed turn stop");
            assert_eq!(stop.code, expected);
            assert!(error.to_string().contains("timed out after 1s"));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }

    async fn run_summary_with_events(
        provider: &dyn ModelProvider,
        accumulated_display_text: String,
        event_tx: Option<&Sender<TurnEvent>>,
        on_delta: Option<&Sender<StreamDelta>>,
    ) -> anyhow::Result<String> {
        run_summary_with_limit(
            provider,
            accumulated_display_text,
            event_tx,
            on_delta,
            CompletionLimit::LocalIterations(2),
            None,
        )
        .await
    }

    async fn run_summary_with_limit(
        provider: &dyn ModelProvider,
        accumulated_display_text: String,
        event_tx: Option<&Sender<TurnEvent>>,
        on_delta: Option<&Sender<StreamDelta>>,
        limit: CompletionLimit,
        step_timeout_secs: Option<u64>,
    ) -> anyhow::Result<String> {
        let mut history = vec![ChatMessage::user("do the work")];
        let pacing = PacingConfig {
            step_timeout_secs,
            ..PacingConfig::default()
        };
        let knobs = LoopKnobs::default(); // GracefulSummary
        let multimodal_config = MultimodalConfig::default();
        finish_after_max_iterations(
            &mut None,
            provider,
            &mut history,
            "custom",
            "test-model",
            "test-model",
            None,
            &pacing,
            None,
            limit,
            accumulated_display_text,
            "trace-req-test",
            &knobs,
            event_tx,
            on_delta,
            None,
            None,
            &multimodal_config,
            None,
            None,
            None,
            None,
            |_, _| ResolvedContextLimits::legacy_fallback(0),
            &mut false,
            None,
            &crate::observability::NoopObserver,
            None,
            crate::agent::turn::ToolContextRetention::keep_all(),
            None,
            None,
        )
        .await
    }

    async fn run_summary(provider: &dyn ModelProvider) -> anyhow::Result<String> {
        run_summary_with_events(provider, String::new(), None, None).await
    }

    struct BlockingSummaryProvider {
        entered: Arc<tokio::sync::Notify>,
        verify_goal_context: bool,
    }
    #[async_trait]
    impl ModelProvider for BlockingSummaryProvider {
        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("unused")
        }
        async fn chat(
            &self,
            _: ChatRequest<'_>,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            if self.verify_goal_context {
                let context = crate::goal_accounting::GoalForegroundContext::current_for_child()
                    .unwrap()
                    .unwrap();
                assert_eq!(context.scope_identity().task_id(), "goal-summary");
                assert_eq!(context.scope_identity().session_id(), "session-summary");
                assert_eq!(context.scope_identity().execution_epoch(), 1);
                assert_eq!(context.depth(), 0);
                assert!(context.deadline().is_some());
                assert!(
                    zeroclaw_api::tool::ToolExecutionContext::current()
                        .is_some_and(|context| context.is_goal_foreground())
                );
            }
            self.entered.notify_one();
            std::future::pending().await
        }
    }
    impl Attributable for BlockingSummaryProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            "blocking-summary"
        }
    }

    struct BlockingSummaryAccounting {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        settlements: Arc<AtomicUsize>,
        inner: Option<Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting>>,
    }
    #[async_trait]
    impl zeroclaw_goal::accounting::GoalOperationAccounting for BlockingSummaryAccounting {
        fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
            Ok(zeroclaw_goal::accounting::GoalOperationGuard::new(()))
        }

        async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
            Ok(zeroclaw_goal::task::GoalDispatchStart::new(
                Arc::new(tokio::sync::Mutex::new(())).lock_owned().await,
            ))
        }

        async fn release_unstarted(&self) -> anyhow::Result<()> {
            anyhow::bail!("summary must settle after entering dispatch")
        }

        async fn admit(
            &self,
            request: zeroclaw_goal::accounting::GoalOperationRequest,
        ) -> anyhow::Result<()> {
            match &self.inner {
                Some(inner) => inner.admit(request).await,
                None => Ok(()),
            }
        }
        async fn settle(
            &self,
            settlement: zeroclaw_goal::accounting::GoalOperationSettlement,
        ) -> anyhow::Result<()> {
            assert_eq!(
                settlement.accounting_state,
                zeroclaw_goal::GoalAccountingState::OutcomeUnknown
            );
            self.settlements.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            self.release.notified().await;
            if let Some(inner) = &self.inner {
                return inner.settle(settlement).await;
            }
            Err(zeroclaw_goal::accounting::GoalAccountingFailure::settled(
                zeroclaw_goal::GoalAccountingState::OutcomeUnknown,
                &["summary settlement".into()],
            )
            .into())
        }
        async fn pricing_complete(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
    }

    async fn run_controlled_goal_summary(
        provider: &dyn ModelProvider,
        token: &tokio_util::sync::CancellationToken,
        step_timeout: Option<u64>,
    ) -> anyhow::Result<String> {
        let mut history = vec![ChatMessage::user("do the work")];
        let pacing = PacingConfig {
            step_timeout_secs: step_timeout,
            ..PacingConfig::default()
        };
        finish_after_max_iterations(
            &mut None,
            provider,
            &mut history,
            "custom",
            "test-model",
            "test-model",
            None,
            &pacing,
            Some(token),
            CompletionLimit::LocalIterations(2),
            String::new(),
            "goal-summary",
            &LoopKnobs::default(),
            None,
            None,
            None,
            None,
            &MultimodalConfig::default(),
            None,
            None,
            None,
            None,
            |_, _| ResolvedContextLimits::legacy_fallback(0),
            &mut false,
            None,
            &crate::observability::NoopObserver,
            None,
            crate::agent::turn::ToolContextRetention::keep_all(),
            None,
            None,
        )
        .await
    }

    async fn assert_goal_summary_drain(step_timeout: Option<u64>, unbounded_parent: bool) {
        use zeroclaw_goal::accounting::{
            GOAL_OPERATION_ACCOUNTING, GoalOperationAccountingFactory,
        };
        let directory = tempfile::TempDir::new().unwrap();
        let handle = crate::control_plane::ControlPlaneHandle::open(directory.path()).unwrap();
        let identity =
            zeroclaw_goal::GoalExecutionScope::new("goal-summary", "session-summary", 1).unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        let inner = if unbounded_parent {
            let store = handle.goal_store().unwrap();
            let task = crate::control_plane::TaskRecord {
                id: identity.task_id().into(),
                kind: crate::control_plane::TaskKind::Goal,
                agent: "main".into(),
                status: crate::control_plane::TaskStatus::Running,
                owner_pid: std::process::id(),
                owner_boot_id: handle.boot_id.clone(),
                heartbeat_at: None,
                depth: 0,
                parent_id: None,
                originator_route: None,
                originator_chain: Vec::new(),
                delivered: false,
                idem_key: None,
                principal_id: None,
                session_id: Some(identity.session_id().into()),
                execution_epoch: identity.execution_epoch(),
                started_at: chrono::Utc::now().to_rfc3339(),
                finished_at: None,
            };
            let goal = zeroclaw_goal::GoalTaskRecord {
                task_id: task.id.clone(),
                objective: "summary deadline proof".into(),
                ..Default::default()
            };
            assert_eq!(
                store
                    .create_or_replace_session_goal(task, goal)
                    .await
                    .unwrap(),
                zeroclaw_goal::GoalTransitionResult::Applied
            );
            let tracker = Arc::new(
                crate::cost::CostTracker::new(CostConfig::default(), directory.path()).unwrap(),
            );
            let pricer = Arc::new(crate::goal_accounting::ModelProviderGoalUsagePricer::new(
                Arc::new(HashMap::new()),
            ));
            let factory = crate::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
                store, tracker, "main", pricer,
            )
            .unwrap();
            Some(factory.for_scope(identity.clone()))
        } else {
            None
        };
        let root = crate::goal_accounting::GoalForegroundContext::new_root(
            identity,
            handle,
            token.clone(),
            (!unbounded_parent)
                .then(|| tokio::time::Instant::now() + std::time::Duration::from_secs(30)),
        );
        let provider_entered = Arc::new(tokio::sync::Notify::new());
        let settlement_entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let settlements = Arc::new(AtomicUsize::new(0));
        let provider = BlockingSummaryProvider {
            entered: provider_entered.clone(),
            verify_goal_context: unbounded_parent,
        };
        let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            Arc::new(BlockingSummaryAccounting {
                entered: settlement_entered.clone(),
                release: release.clone(),
                settlements: settlements.clone(),
                inner,
            });
        let future = GOAL_OPERATION_ACCOUNTING.scope(
            Some(accountant),
            root.scope(run_controlled_goal_summary(&provider, &token, step_timeout)),
        );
        let mut future = Box::pin(future);
        tokio::select! {
            () = provider_entered.notified() => {},
            result = &mut future => panic!("summary returned before provider admission: {}", result.is_ok()),
        }
        if unbounded_parent {
            let goal = root
                .control_plane()
                .goal_store()
                .unwrap()
                .get_goal_task("goal-summary")
                .await
                .unwrap()
                .unwrap();
            assert!(goal.pending_call_id.is_some());
        }
        if step_timeout.is_none() {
            token.cancel();
        }
        tokio::select! {
            () = settlement_entered.notified() => {},
            result = &mut future => panic!("summary returned before settlement: {}", result.is_ok()),
        }
        if unbounded_parent {
            let goal = root
                .control_plane()
                .goal_store()
                .unwrap()
                .get_goal_task("goal-summary")
                .await
                .unwrap()
                .unwrap();
            assert!(goal.pending_call_id.is_some());
            assert!(!token.is_cancelled());
        }
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(future.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        release.notify_one();
        let error = future.await.unwrap_err();
        assert_eq!(settlements.load(Ordering::SeqCst), 1);
        let failure = error
            .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
            .unwrap();
        assert_eq!(
            failure.accounting_state(),
            zeroclaw_goal::GoalAccountingState::OutcomeUnknown
        );
        assert!(!failure.has_pending_operation());
        if unbounded_parent {
            let goal = root
                .control_plane()
                .goal_store()
                .unwrap()
                .get_goal_task("goal-summary")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                goal.accounting_state,
                zeroclaw_goal::GoalAccountingState::OutcomeUnknown
            );
            assert!(goal.pending_call_id.is_none());
        }
        let stop = zeroclaw_api::turn_stop::turn_stop(&error).unwrap();
        assert_eq!(
            stop.code,
            zeroclaw_api::turn_stop::TurnStopCode::MaxIterations
        );
        if step_timeout.is_some() {
            assert!(
                stop.to_string()
                    .contains("Final summary LLM call timed out")
            );
        }
    }

    #[tokio::test]
    async fn goal_summary_cancellation_awaits_query_settlement() {
        assert_goal_summary_drain(None, false).await;
    }

    #[tokio::test]
    async fn goal_summary_step_timeout_awaits_query_settlement() {
        assert_goal_summary_drain(Some(1), false).await;
    }

    #[tokio::test]
    async fn goal_unbounded_parent_summary_step_timeout_drains_real_accountant() {
        assert_goal_summary_drain(Some(1), true).await;
    }

    struct InterruptedSummaryProvider {
        calls: Arc<AtomicUsize>,
        cancel_on_second: Option<tokio_util::sync::CancellationToken>,
    }

    #[async_trait]
    impl ModelProvider for InterruptedSummaryProvider {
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
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(ChatResponse {
                    text: None,
                    tool_calls: Vec::new(),
                    usage: Some(TokenUsage {
                        input_tokens: Some(80),
                        output_tokens: Some(5),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                        ..Default::default()
                    }),
                    reasoning_content: None,
                });
            }
            if let Some(token) = &self.cancel_on_second {
                token.cancel();
            }
            std::future::pending().await
        }
    }

    impl Attributable for InterruptedSummaryProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "interrupted-summary-provider"
        }
    }

    #[derive(Clone, Copy, Default)]
    enum AccountingFault {
        #[default]
        None,
        Release,
        Settlement,
        DurableRejection,
    }

    #[derive(Default)]
    struct SummaryAccounting {
        admissions: AtomicUsize,
        releases: AtomicUsize,
        cancel_on_admit: Option<tokio_util::sync::CancellationToken>,
        fault: AccountingFault,
        settlements: parking_lot::Mutex<Vec<zeroclaw_goal::accounting::GoalOperationSettlement>>,
    }

    #[async_trait]
    impl zeroclaw_goal::accounting::GoalOperationAccounting for SummaryAccounting {
        fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
            Ok(zeroclaw_goal::accounting::GoalOperationGuard::new(()))
        }
        async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
            Ok(zeroclaw_goal::task::GoalDispatchStart::new(
                std::sync::Arc::new(tokio::sync::Mutex::new(()))
                    .lock_owned()
                    .await,
            ))
        }
        async fn admit(
            &self,
            _request: zeroclaw_goal::accounting::GoalOperationRequest,
        ) -> anyhow::Result<()> {
            self.admissions.fetch_add(1, Ordering::SeqCst);
            if let Some(token) = &self.cancel_on_admit {
                token.cancel();
            }
            Ok(())
        }

        async fn settle(
            &self,
            settlement: zeroclaw_goal::accounting::GoalOperationSettlement,
        ) -> anyhow::Result<()> {
            self.settlements.lock().push(settlement);
            match self.fault {
                AccountingFault::Settlement => anyhow::bail!("fixture settlement failed"),
                AccountingFault::DurableRejection => {
                    Err(zeroclaw_goal::accounting::GoalAccountingFailure::settled(
                        zeroclaw_goal::GoalAccountingState::Invalid,
                        &["fixture durable rejection".into()],
                    )
                    .into())
                }
                _ => Ok(()),
            }
        }

        async fn release_unstarted(&self) -> anyhow::Result<()> {
            self.releases.fetch_add(1, Ordering::SeqCst);
            if matches!(self.fault, AccountingFault::Release) {
                anyhow::bail!("fixture release failed");
            }
            Ok(())
        }

        async fn pricing_complete(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
    }

    async fn run_controlled_summary(
        provider: &dyn ModelProvider,
        cancellation_token: Option<&tokio_util::sync::CancellationToken>,
        event_tx: Option<&Sender<TurnEvent>>,
    ) -> anyhow::Result<String> {
        run_controlled_summary_with_hooks(provider, cancellation_token, event_tx, None).await
    }

    async fn run_controlled_summary_with_hooks(
        provider: &dyn ModelProvider,
        cancellation_token: Option<&tokio_util::sync::CancellationToken>,
        event_tx: Option<&Sender<TurnEvent>>,
        hooks: Option<&crate::hooks::HookRunner>,
    ) -> anyhow::Result<String> {
        let mut history = vec![ChatMessage::user("do the work")];
        let pacing = PacingConfig {
            step_timeout_secs: Some(1),
            ..PacingConfig::default()
        };
        finish_after_max_iterations(
            &mut None,
            provider,
            &mut history,
            "reliable",
            "test-model",
            "test-model",
            None,
            &pacing,
            cancellation_token,
            CompletionLimit::LocalIterations(2),
            String::new(),
            "trace-interrupted-summary",
            &LoopKnobs::default(),
            event_tx,
            None,
            None,
            None,
            &MultimodalConfig::default(),
            None,
            hooks,
            None,
            None,
            |_, _| ResolvedContextLimits::legacy_fallback(0),
            &mut false,
            None,
            &crate::observability::NoopObserver,
            None,
            crate::agent::turn::ToolContextRetention::keep_all(),
            None,
            None,
        )
        .await
    }

    struct SummaryPreparationHook {
        calls: Arc<AtomicUsize>,
        pending: bool,
        cancel: Option<tokio_util::sync::CancellationToken>,
    }

    #[async_trait]
    impl crate::hooks::HookHandler for SummaryPreparationHook {
        fn name(&self) -> &str {
            "summary-preparation"
        }

        async fn before_llm_call(
            &self,
            _messages: &mut Vec<ChatMessage>,
            _model: &mut String,
        ) -> crate::hooks::HookResult<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(token) = &self.cancel {
                token.cancel();
            }
            if self.pending {
                std::future::pending().await
            } else {
                crate::hooks::HookResult::Continue(())
            }
        }
    }

    async fn assert_interrupted_summary_preparation_does_not_admit(cancel: bool) {
        let token = tokio_util::sync::CancellationToken::new();
        let provider_calls = Arc::new(AtomicUsize::new(0));
        let provider = CountingUsageProvider {
            calls: Arc::clone(&provider_calls),
            delay: Duration::ZERO,
        };
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let mut hooks = crate::hooks::HookRunner::new();
        hooks.register(Box::new(SummaryPreparationHook {
            calls: Arc::clone(&hook_calls),
            pending: true,
            cancel: cancel.then(|| token.clone()),
        }));
        let accountant = Arc::new(SummaryAccounting::default());
        let accounting: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            accountant.clone();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING.scope(
                Some(accounting),
                run_controlled_summary_with_hooks(
                    &provider,
                    cancel.then_some(&token),
                    None,
                    Some(&hooks),
                ),
            ),
        )
        .await
        .expect("summary preparation must not remain stuck");
        let error = result.expect_err("interrupted preparation must stop the summary");
        if cancel {
            assert!(error.downcast_ref::<super::ToolLoopCancelled>().is_some());
        } else {
            assert_eq!(
                zeroclaw_api::turn_stop::turn_stop(&error).unwrap().code,
                zeroclaw_api::turn_stop::TurnStopCode::MaxIterations
            );
            assert!(error.to_string().contains("step_timeout_secs"));
        }
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
        assert_eq!(provider_calls.load(Ordering::SeqCst), 0);
        assert_eq!(accountant.admissions.load(Ordering::SeqCst), 0);
        assert_eq!(accountant.releases.load(Ordering::SeqCst), 0);
        assert!(accountant.settlements.lock().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_summary_preparation_timeout_does_not_admit_goal() {
        assert_interrupted_summary_preparation_does_not_admit(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_summary_preparation_cancellation_does_not_admit_goal() {
        assert_interrupted_summary_preparation_does_not_admit(true).await;
    }

    #[tokio::test]
    async fn graceful_summary_preparation_completed_admits_goal() {
        let provider_calls = Arc::new(AtomicUsize::new(0));
        let provider = CountingUsageProvider {
            calls: Arc::clone(&provider_calls),
            delay: Duration::ZERO,
        };
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let mut hooks = crate::hooks::HookRunner::new();
        hooks.register(Box::new(SummaryPreparationHook {
            calls: Arc::clone(&hook_calls),
            pending: false,
            cancel: None,
        }));
        let accountant = Arc::new(SummaryAccounting::default());
        let accounting: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            accountant.clone();
        let result = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(accounting),
                run_controlled_summary_with_hooks(&provider, None, None, Some(&hooks)),
            )
            .await
            .expect("completed preparation must allow the summary");
        assert!(result.contains("wrap-up summary"));
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
        assert_eq!(accountant.admissions.load(Ordering::SeqCst), 1);
        assert_eq!(accountant.releases.load(Ordering::SeqCst), 0);
        assert_eq!(accountant.settlements.lock().len(), 1);
    }

    async fn assert_interrupted_summary_settles(cancel: bool) {
        let token = tokio_util::sync::CancellationToken::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "reliable",
            vec![(
                "primary".to_string(),
                Box::new(InterruptedSummaryProvider {
                    calls: Arc::clone(&calls),
                    cancel_on_second: cancel.then(|| token.clone()),
                }),
            )],
            1,
            50,
        );
        let accountant = Arc::new(SummaryAccounting::default());
        let accounting: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            accountant.clone();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
        let result = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(accounting),
                run_controlled_summary(&provider, cancel.then_some(&token), Some(&event_tx)),
            )
            .await;
        assert!(result.is_err(), "interruption must stop the summary");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(accountant.admissions.load(Ordering::SeqCst), 1);
        assert_eq!(accountant.releases.load(Ordering::SeqCst), 0);
        let settlements = accountant.settlements.lock();
        assert_eq!(settlements.len(), 1, "the admitted operation must settle");
        assert_eq!(
            settlements[0].accounting_state,
            zeroclaw_goal::task::GoalAccountingState::OutcomeUnknown
        );
        assert_eq!(settlements[0].events.len(), 1);
        assert_eq!(settlements[0].events[0].usage.input_tokens, Some(80));
        assert_eq!(settlements[0].events[0].usage.output_tokens, Some(5));
        drop(settlements);
        let mut usage_events = 0;
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::Usage {
                input_tokens: Some(80),
                output_tokens: Some(5),
                accepted: false,
                ..
            } = event
            {
                usage_events += 1;
            }
        }
        assert_eq!(
            usage_events, 1,
            "known usage must reach the event sink once"
        );
    }

    #[tokio::test]
    async fn graceful_summary_cancellation_settles_prior_attempt_usage() {
        assert_interrupted_summary_settles(true).await;
    }

    #[tokio::test]
    async fn graceful_summary_timeout_settles_prior_attempt_usage() {
        assert_interrupted_summary_settles(false).await;
    }

    async fn assert_ordinary_interrupted_summary_bills_prior_attempt(cancel: bool) {
        let directory = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            crate::cost::CostTracker::new(
                CostConfig {
                    enabled: true,
                    ..CostConfig::default()
                },
                directory.path(),
            )
            .unwrap(),
        );
        let pricing = Arc::new(HashMap::from([(
            "primary".to_owned(),
            HashMap::from([
                ("test-model.input".to_owned(), 1.0),
                ("test-model.output".to_owned(), 2.0),
            ]),
        )]));
        let context = ToolLoopCostTrackingContext::new(Arc::clone(&tracker), pricing);
        let turn_usage = Arc::clone(&context.turn_usage);
        let token = tokio_util::sync::CancellationToken::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "reliable",
            vec![(
                "primary".to_owned(),
                Box::new(InterruptedSummaryProvider {
                    calls: Arc::clone(&calls),
                    cancel_on_second: cancel.then(|| token.clone()),
                }),
            )],
            1,
            50,
        );
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
        let result = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(
                Some(context),
                run_controlled_summary(&provider, cancel.then_some(&token), Some(&event_tx)),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let usage = *turn_usage.lock();
        // A stopped summary still bills the earlier completed attempt. It
        // has no accepted answer or per-attempt usage event to publish.
        assert_eq!((usage.input_tokens, usage.output_tokens), (80, 5));
        assert_eq!(usage.last_input_tokens, 0);
        assert_eq!(
            tracker
                .get_summary_in_bounds(None, None)
                .unwrap()
                .request_count,
            1
        );
        while let Ok(event) = event_rx.try_recv() {
            assert!(!matches!(event, TurnEvent::Usage { .. }));
        }
    }

    #[tokio::test]
    async fn graceful_summary_ordinary_cancel_bills_prior_attempt() {
        assert_ordinary_interrupted_summary_bills_prior_attempt(true).await;
    }

    #[tokio::test]
    async fn graceful_summary_ordinary_timeout_bills_prior_attempt() {
        assert_ordinary_interrupted_summary_bills_prior_attempt(false).await;
    }

    struct FailingSummaryProvider;

    #[async_trait]
    impl ModelProvider for FailingSummaryProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("upstream exploded: detail-7")
        }
    }

    impl Attributable for FailingSummaryProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "failing-summary-provider"
        }
    }

    #[tokio::test]
    async fn graceful_summary_ordinary_failure_keeps_limit_as_display() {
        let error = run_summary(&FailingSummaryProvider).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            CompletionLimit::LocalIterations(2).explanation()
        );
        assert_eq!(
            format!("{error:#}")
                .matches("upstream exploded: detail-7")
                .count(),
            1
        );
        assert_eq!(
            zeroclaw_api::turn_stop::turn_stop(&error).unwrap().code,
            zeroclaw_api::turn_stop::TurnStopCode::MaxIterations
        );
    }

    async fn settle_twelve_tokens(
        accountant: &dyn zeroclaw_goal::accounting::GoalOperationAccounting,
    ) {
        use zeroclaw_goal::accounting::{
            GoalOperationRequest, GoalOperationSettlement, GoalUsageEvent, GoalUsagePricing,
        };

        accountant
            .admit(GoalOperationRequest::new("fallback", "model"))
            .await
            .unwrap();
        accountant
            .settle(GoalOperationSettlement {
                issues: Vec::new(),
                accounting_state: zeroclaw_goal::GoalAccountingState::Complete,
                events: vec![GoalUsageEvent {
                    provider_ref: "fallback".into(),
                    model: "model".into(),
                    usage: TokenUsage {
                        input_tokens: Some(10),
                        output_tokens: Some(2),
                        cached_input_tokens: Some(0),
                        cache_creation_input_tokens: Some(0),
                        ..Default::default()
                    },
                    pricing: GoalUsagePricing::RateSheet,
                }],
            })
            .await
            .unwrap();
    }

    async fn assert_failed_summary(
        accounting: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting>,
        limit: CompletionLimit,
        detail: &str,
    ) {
        use zeroclaw_goal::accounting::{GOAL_OPERATION_ACCOUNTING, GoalAccountingFailure};
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = CountingUsageProvider {
            calls: Arc::clone(&calls),
            delay: Duration::ZERO,
        };
        let error = GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(accounting),
                run_summary_with_limit(&provider, String::new(), None, None, limit, None),
            )
            .await
            .unwrap_err();

        assert_eq!(
            zeroclaw_api::turn_stop::turn_stop(&error).unwrap().code,
            limit.code(),
            "{limit:?}"
        );
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<GoalAccountingFailure>()),
            "{limit:?}"
        );
        assert_eq!(format!("{error:#}").matches(detail).count(), 1, "{error:#}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    const SUMMARY_LIMITS: [CompletionLimit; 3] = [
        CompletionLimit::LocalIterations(2),
        CompletionLimit::ExecutionTree,
        CompletionLimit::LoopDetected,
    ];

    #[tokio::test]
    async fn graceful_summary_release_failure_keeps_accounting_type_and_limit() {
        use crate::goal_accounting::tests::{DispatchProbe, DispatchProbeMode, fixture};
        use zeroclaw_goal::accounting::{GoalOperationAccounting, GoalOperationAccountingFactory};

        const DETAIL: &str = "fixture release outcome uncertain after commit";
        for limit in SUMMARY_LIMITS {
            let (store, factory, _tracker, scope, _directory) = fixture().await;
            let accountant = factory.for_scope(scope.clone());
            settle_twelve_tokens(accountant.as_ref()).await;
            let probe = Arc::new(DispatchProbe::new(
                accountant,
                store,
                scope,
                DispatchProbeMode::LowerBudgetReleaseFailed(DETAIL),
            ));
            let accounting: Arc<dyn GoalOperationAccounting> = probe.clone();
            assert_failed_summary(accounting, limit, DETAIL).await;
            assert_eq!(probe.releases.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn summary_error_log_scrubs_before_truncation() {
        let prefix = format!(
            "{}https://example.org/bot",
            " ".repeat(490 - "https://example.org/bot".len())
        );
        let error = anyhow::Error::msg(format!("{prefix}123456:ABC-def_GHI/getUpdates"));
        let logged = super::summary_error_for_log(&error);
        assert!(logged.starts_with(&format!("{prefix}[REDACTED")));
        assert!(logged.ends_with("..."));
        assert_eq!(logged.len(), 503);
        let query =
            anyhow::Error::msg("failure at https://example.org/path?detail=private-query#fragment");
        let logged = super::summary_error_for_log(&query);
        assert!(logged.contains("example.org/path"));
        assert!(!logged.contains("private-query"));
        assert!(!logged.contains("fragment"));
    }

    #[tokio::test]
    async fn summary_error_log_preserves_only_safe_details_at_both_sinks() {
        use super::super::summary_compaction::tests::run_interrupted_compaction;
        use crate::goal_accounting::tests::{DispatchProbe, DispatchProbeMode, fixture};
        use zeroclaw_goal::accounting::{
            GOAL_OPERATION_ACCOUNTING, GoalOperationAccounting, GoalOperationAccountingFactory,
        };

        const CASE: &str = "summary-log-release";
        const CLEAN: &str = "fixture release outcome uncertain";
        const SENSITIVE: &str =
            "fixture release failed for https://api.telegram.org/bot123456:ABC-def_GHI/getUpdates";
        let _guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let installed = zeroclaw_log::current_broadcast_hook().is_none();
        let mut logs = zeroclaw_log::subscribe_or_install();
        let mut leaked = Vec::new();
        for detail in [CLEAN, SENSITIVE] {
            for compact in [false, true] {
                let (store, factory, _tracker, scope, _directory) = fixture().await;
                let accountant = factory.for_scope(scope.clone());
                settle_twelve_tokens(accountant.as_ref()).await;
                let probe = Arc::new(DispatchProbe::new(
                    accountant,
                    store,
                    scope,
                    DispatchProbeMode::LowerBudgetReleaseFailed(detail),
                ));
                let accounting: Arc<dyn GoalOperationAccounting> = probe.clone();
                ::zeroclaw_log::scope!(test_case: CASE, => async {
                    if compact {
                        let calls = Arc::new(AtomicUsize::new(0));
                        let provider = CountingUsageProvider { calls: calls.clone(), delay: Duration::ZERO };
                        let (tx, _rx) = tokio::sync::mpsc::channel(16);
                        let outcome = GOAL_OPERATION_ACCOUNTING.scope(Some(accounting),
                            run_interrupted_compaction(&provider, None, &tx, CASE)).await;
                        let error = outcome.unwrap_err();
                        assert!(error.chain().any(|cause| cause.is::<zeroclaw_goal::accounting::GoalAccountingFailure>()));
                        assert_eq!(error.to_string().matches(detail).count(), 1);
                        assert_eq!(calls.load(Ordering::SeqCst), 0);
                    } else {
                        assert_failed_summary(accounting, SUMMARY_LIMITS[0], detail).await;
                    }
                }).await;
                assert_eq!(probe.releases.load(Ordering::SeqCst), 1);
                let mut matched = 0;
                loop {
                    let record = match logs.try_recv() {
                        Ok(record) => record,
                        Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                        Err(error) => panic!("incomplete capture: {error}"),
                    };
                    let attrs = &record["attributes"];
                    if attrs["test_case"] != CASE {
                        continue;
                    }
                    if record.to_string().contains("123456:ABC-def_GHI") {
                        leaked.push(record["message"].clone());
                    }
                    let Some(error) = attrs["error"].as_str() else {
                        continue;
                    };
                    matched += 1;
                    assert_eq!(record["event"]["action"], "fail");
                    assert_eq!(record["event"]["outcome"], "failure");
                    if compact {
                        assert_eq!(
                            record["message"],
                            "Summary compaction skipped; history left unchanged"
                        );
                        assert_eq!(record["severity_text"], "WARN");
                        assert_eq!(attrs["trace_id"], CASE);
                        assert_eq!(attrs["model_provider"], "fallback");
                        assert_eq!(attrs["model"], "model");
                    } else {
                        assert_eq!(
                            record["message"],
                            "final summary LLM call failed after iteration exhaustion; bailing"
                        );
                        assert_eq!(record["severity_text"], "ERROR");
                        assert_eq!(attrs["trace_id"], "trace-req-test");
                        assert_eq!(attrs["provider"], "custom");
                        assert_eq!(attrs["model"], "test-model");
                        assert_eq!(attrs["limit"], "LocalIterations(2)");
                    }
                    if detail == CLEAN {
                        assert_eq!(error.matches(CLEAN).count(), 1);
                    } else {
                        assert!(error.contains("fixture release failed"));
                        if !error.contains("123456:ABC-def_GHI") {
                            assert_eq!(error.matches("[REDACTED_BOT_TOKEN]").count(), 1);
                        }
                    }
                }
                assert_eq!(matched, 1);
            }
        }
        if installed {
            zeroclaw_log::clear_broadcast_hook();
        }
        assert!(leaked.is_empty(), "unscrubbed summary records: {leaked:?}");
    }

    #[tokio::test]
    async fn graceful_summary_unreadable_ledger_keeps_accounting_type_and_limit() {
        use zeroclaw_goal::accounting::GoalOperationAccountingFactory;

        for limit in SUMMARY_LIMITS {
            let (_store, factory, tracker, scope, directory) =
                crate::goal_accounting::tests::fixture().await;
            std::fs::create_dir_all(directory.path().join("state/costs.jsonl")).unwrap();
            let detail = format!(
                "{:#}",
                tracker
                    .get_strict_usage_totals_for_task_with_pricing(scope.task_id())
                    .unwrap_err()
            );
            assert_failed_summary(factory.for_scope(scope), limit, &detail).await;
        }
    }
    #[tokio::test]
    async fn graceful_summary_goal_budget_refusal_preserves_budget_stop() {
        use zeroclaw_goal::accounting::GoalOperationAccountingFactory;
        use zeroclaw_goal::{GoalTaskRegistry, GoalTransitionResult};
        let (store, factory, _tracker, scope, _directory) =
            crate::goal_accounting::tests::fixture().await;
        let accountant = factory.for_scope(scope.clone());
        settle_twelve_tokens(accountant.as_ref()).await;
        assert_eq!(
            store
                .update_session_goal_limits(
                    scope.task_id(),
                    scope.session_id(),
                    scope.execution_epoch(),
                    Some(1),
                    None
                )
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = CountingUsageProvider {
            calls: Arc::clone(&calls),
            delay: Duration::ZERO,
        };
        for limit in SUMMARY_LIMITS {
            let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
                .scope(
                    Some(accountant.clone()),
                    run_summary_with_limit(&provider, String::new(), None, None, limit, None),
                )
                .await
                .unwrap_err();
            assert_eq!(
                zeroclaw_api::turn_stop::turn_stop(&error).unwrap().code,
                zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let task = store
            .current_goal_for_session(scope.session_id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(task.status, zeroclaw_api::task::TaskStatus::Running);
    }

    #[tokio::test]
    async fn graceful_summary_goal_plain_failure_keeps_limit_as_display() {
        let accountant = Arc::new(SummaryAccounting::default());
        let accounting: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            accountant.clone();
        let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(Some(accounting), run_summary(&FailingSummaryProvider))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            CompletionLimit::LocalIterations(2).explanation()
        );
        assert_eq!(
            format!("{error:#}")
                .matches("upstream exploded: detail-7")
                .count(),
            1
        );
        assert_eq!(accountant.settlements.lock().len(), 1);
    }

    #[tokio::test]
    async fn graceful_summary_cancellation_during_admission_releases_without_dispatch() {
        let token = tokio_util::sync::CancellationToken::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = CountingUsageProvider {
            calls: Arc::clone(&calls),
            delay: Duration::ZERO,
        };
        let accountant = Arc::new(SummaryAccounting {
            cancel_on_admit: Some(token.clone()),
            ..SummaryAccounting::default()
        });
        let accounting: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            accountant.clone();
        let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(accounting),
                run_controlled_summary(&provider, Some(&token), None),
            )
            .await
            .expect_err("cancellation must stop the summary");
        assert!(error.downcast_ref::<super::ToolLoopCancelled>().is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(accountant.admissions.load(Ordering::SeqCst), 1);
        assert_eq!(accountant.releases.load(Ordering::SeqCst), 1);
        assert!(accountant.settlements.lock().is_empty());
    }

    async fn assert_real_goal_interruption_settles(cancel: bool) {
        use zeroclaw_api::task::{TaskKind, TaskRecord, TaskStatus};
        use zeroclaw_goal::accounting::GoalOperationAccountingFactory;
        use zeroclaw_goal::{
            GoalAccountingState, GoalExecutionScope, GoalTaskRecord, GoalTaskRegistry,
            GoalTransitionResult,
        };

        let store = Arc::new(crate::control_plane::SqliteTaskStore::new_in_memory().unwrap());
        let scope = GoalExecutionScope::new("summary-goal", "summary-session", 1).unwrap();
        let task = TaskRecord {
            id: scope.task_id().to_owned(),
            kind: TaskKind::Goal,
            agent: "main".to_owned(),
            status: TaskStatus::Running,
            owner_pid: 1,
            owner_boot_id: "test-boot".to_owned(),
            heartbeat_at: None,
            depth: 0,
            parent_id: None,
            originator_route: None,
            originator_chain: Vec::new(),
            delivered: false,
            idem_key: None,
            principal_id: Some("test-principal".to_owned()),
            session_id: Some(scope.session_id().to_owned()),
            execution_epoch: 1,
            started_at: "2026-01-01T00:00:00Z".to_owned(),
            finished_at: None,
        };
        let goal = GoalTaskRecord {
            task_id: task.id.clone(),
            objective: "finish the work".to_owned(),
            ..GoalTaskRecord::default()
        };
        assert_eq!(
            store
                .create_or_replace_session_goal(task, goal)
                .await
                .unwrap(),
            GoalTransitionResult::Applied
        );
        let directory = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            crate::cost::CostTracker::new(
                CostConfig {
                    enabled: false,
                    ..CostConfig::default()
                },
                directory.path(),
            )
            .unwrap(),
        );
        let pricing = Arc::new(HashMap::from([(
            "primary".to_owned(),
            HashMap::from([
                ("test-model.input".to_owned(), 1.0),
                ("test-model.output".to_owned(), 2.0),
            ]),
        )]));
        let pricer = Arc::new(crate::goal_accounting::ModelProviderGoalUsagePricer::new(
            Arc::clone(&pricing),
        ));
        let factory = crate::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
            store.clone(),
            Arc::clone(&tracker),
            "main",
            pricer,
        )
        .unwrap();
        let accountant = factory.for_scope(scope.clone());
        let context = ToolLoopCostTrackingContext::new(Arc::clone(&tracker), pricing);
        let token = tokio_util::sync::CancellationToken::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "reliable",
            vec![(
                "primary".to_owned(),
                Box::new(InterruptedSummaryProvider {
                    calls: Arc::clone(&calls),
                    cancel_on_second: cancel.then(|| token.clone()),
                }),
            )],
            1,
            50,
        );
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
        let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(Arc::clone(&accountant)),
                TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                    Some(context),
                    run_controlled_summary(&provider, cancel.then_some(&token), Some(&event_tx)),
                ),
            )
            .await
            .expect_err("the in-flight summary was cancelled");
        let accounting_failure = error
            .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
            .expect("interruption with unknown usage must retain its accounting failure");
        assert_eq!(
            accounting_failure.accounting_state(),
            GoalAccountingState::OutcomeUnknown
        );
        if cancel {
            assert!(error.chain().any(|cause| matches!(
                cause.downcast_ref::<super::ModelQueryInterruption>(),
                Some(super::ModelQueryInterruption::Cancelled)
            )));
        } else {
            assert!(
                zeroclaw_api::turn_stop::turn_stop(&error)
                    .expect("timed out summary retains its typed stop")
                    .to_string()
                    .contains("Final summary LLM call timed out")
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing(scope.task_id())
                .unwrap()
                .0,
            85,
            "the rejected attempt is written once to the canonical ledger"
        );
        let goal = store.get_goal_task(scope.task_id()).await.unwrap().unwrap();
        assert_eq!(goal.accounting_state, GoalAccountingState::OutcomeUnknown);
        assert!(goal.pending_call_id.is_none());
        assert!(goal.pending_call_epoch.is_none());
        assert!(
            accountant
                .admit(zeroclaw_goal::accounting::GoalOperationRequest::new(
                    "primary",
                    "test-model",
                ))
                .await
                .is_err(),
            "unknown accounting must fence a successor call"
        );
        let mut usage_events = 0;
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::Usage {
                input_tokens: Some(80),
                output_tokens: Some(5),
                accepted: false,
                ..
            } = event
            {
                usage_events += 1;
            }
        }
        assert_eq!(usage_events, 1);
    }

    #[tokio::test]
    async fn graceful_summary_cancel_settles_real_goal_ledger_and_fence() {
        assert_real_goal_interruption_settles(true).await;
    }

    #[tokio::test]
    async fn graceful_summary_timeout_settles_real_goal_ledger_and_fence() {
        assert_real_goal_interruption_settles(false).await;
    }

    async fn failed_compaction(
        provider: &dyn ModelProvider,
        fault: AccountingFault,
        token: Option<&tokio_util::sync::CancellationToken>,
        expected_usage: &[(u64, u64, bool)],
    ) -> anyhow::Error {
        use super::super::summary_compaction::tests::run_interrupted_compaction;
        use zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING;
        let release = matches!(fault, AccountingFault::Release);
        let accountant = Arc::new(SummaryAccounting {
            cancel_on_admit: token.filter(|_| release).cloned(),
            fault,
            ..Default::default()
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let error = GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(accountant.clone()),
                run_interrupted_compaction(provider, token, &tx, "compaction-accounting"),
            )
            .await
            .unwrap_err();
        assert!(crate::agent::cost::accounting_cause(&error).is_some());
        assert!(!super::super::is_tool_loop_cancelled(&error));
        assert_eq!(accountant.admissions.load(Ordering::SeqCst), 1);
        assert_eq!(
            accountant.releases.load(Ordering::SeqCst),
            usize::from(release)
        );
        assert_eq!(accountant.settlements.lock().len(), usize::from(!release));
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                TurnEvent::Usage {
                    input_tokens,
                    output_tokens,
                    accepted,
                    ..
                } => {
                    events.push((input_tokens.unwrap(), output_tokens.unwrap(), accepted));
                }
                TurnEvent::HistoryTrimmed { .. } => panic!("failed compaction replaced history"),
                _ => {}
            }
        }
        assert_eq!(events, expected_usage);
        let detail = match fault {
            AccountingFault::Release => "fixture release failed",
            AccountingFault::Settlement => "fixture settlement failed",
            AccountingFault::DurableRejection => "fixture durable rejection",
            AccountingFault::None => unreachable!(),
        };
        assert_eq!(error.to_string().matches(detail).count(), 1, "{error}");
        error
    }

    #[tokio::test]
    async fn compaction_goal_failed_settlement_keeps_response_usage_and_operation_cause() {
        let provider = CountingUsageProvider {
            calls: Arc::new(AtomicUsize::new(0)),
            delay: Duration::ZERO,
        };
        let error = failed_compaction(
            &provider,
            AccountingFault::Settlement,
            None,
            &[(100, 20, true)],
        )
        .await;
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        assert_eq!(error.root_cause().to_string(), "fixture settlement failed");
        for fault in [
            AccountingFault::Settlement,
            AccountingFault::DurableRejection,
        ] {
            let error = failed_compaction(
                &SemanticEmptySummaryProvider,
                fault,
                None,
                &[(100, 20, false)],
            )
            .await;
            assert!(
                error
                    .chain()
                    .any(|cause| cause.is::<SemanticEmptyTerminalCompletion>())
            );
            assert_eq!(
                error.to_string().contains("did not become durable"),
                matches!(fault, AccountingFault::Settlement)
            );
        }
        let error = failed_compaction(
            &FailingSummaryProvider,
            AccountingFault::Settlement,
            None,
            &[],
        )
        .await;
        assert!(error.root_cause().to_string().contains("upstream exploded"));
        assert_eq!(error.to_string().matches("detail-7").count(), 1);
    }

    #[tokio::test]
    async fn compaction_goal_failed_cleanup_takes_precedence_over_cancellation() {
        use tokio_util::sync::CancellationToken;
        let token = CancellationToken::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = CountingUsageProvider {
            calls: calls.clone(),
            delay: Duration::ZERO,
        };
        let error = failed_compaction(&provider, AccountingFault::Release, Some(&token), &[]).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(error.to_string().contains("never dispatched"));
        assert_eq!(
            error.to_string().matches("model query cancelled").count(),
            1
        );

        let token = CancellationToken::new();
        let provider = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "reliable",
            vec![(
                "fallback".into(),
                Box::new(InterruptedSummaryProvider {
                    calls: calls.clone(),
                    cancel_on_second: Some(token.clone()),
                }),
            )],
            1,
            50,
        );
        let error = failed_compaction(
            &provider,
            AccountingFault::Settlement,
            Some(&token),
            &[(80, 5, false)],
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(error.to_string().contains("usage settlement"));
        assert_eq!(
            error.to_string().matches("model query cancelled").count(),
            1
        );
    }

    #[tokio::test]
    async fn graceful_summary_settlement_failure_preserves_usage_and_error() {
        let token = tokio_util::sync::CancellationToken::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = zeroclaw_providers::reliable::ReliableModelProvider::new(
            "reliable",
            vec![(
                "primary".to_owned(),
                Box::new(InterruptedSummaryProvider {
                    calls: Arc::clone(&calls),
                    cancel_on_second: Some(token.clone()),
                }),
            )],
            1,
            50,
        );
        let accountant = Arc::new(SummaryAccounting {
            fault: AccountingFault::Settlement,
            ..SummaryAccounting::default()
        });
        let accounting: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            accountant.clone();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
        let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(accounting),
                run_controlled_summary(&provider, Some(&token), Some(&event_tx)),
            )
            .await
            .expect_err("settlement failure must reach the caller");
        let chain = format!("{error:#}");
        assert!(chain.contains("fixture settlement failed"));
        assert!(chain.contains("model query cancelled"));
        assert!(error.to_string().contains("fixture settlement failed"));
        assert!(error.to_string().contains("model query cancelled"));
        assert_eq!(
            error
                .to_string()
                .matches("fixture settlement failed")
                .count(),
            1
        );
        assert_eq!(
            error.to_string().matches("model query cancelled").count(),
            1
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(accountant.settlements.lock().len(), 1);
        let mut usage_events = 0;
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::Usage {
                input_tokens: Some(80),
                output_tokens: Some(5),
                accepted: false,
                ..
            } = event
            {
                usage_events += 1;
            }
        }
        assert_eq!(usage_events, 1);
    }

    #[tokio::test]
    async fn graceful_summary_success_with_settlement_failure_still_projects_usage() {
        let provider = CountingUsageProvider {
            calls: Arc::new(AtomicUsize::new(0)),
            delay: Duration::ZERO,
        };
        let accounting: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            Arc::new(SummaryAccounting {
                fault: AccountingFault::Settlement,
                ..SummaryAccounting::default()
            });
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
        let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(accounting),
                run_controlled_summary(&provider, None, Some(&event_tx)),
            )
            .await
            .expect_err("failed settlement must still fail the summary");
        assert!(format!("{error:#}").contains("fixture settlement failed"));
        let mut usage_events = 0;
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::Usage {
                input_tokens: Some(100),
                output_tokens: Some(20),
                accepted: true,
                ..
            } = event
            {
                usage_events += 1;
            }
        }
        assert_eq!(usage_events, 1);
    }

    struct NativeSummaryProvider;
    impl Attributable for NativeSummaryProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            "native-summary-provider"
        }
    }
    #[async_trait]
    impl ModelProvider for NativeSummaryProvider {
        async fn chat_with_system(
            &self,
            _system: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("summary must use ChatRequest")
        }
        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            assert_eq!(
                request.thinking_level,
                zeroclaw_api::current_native_thinking_level()
            );
            assert!(request.thinking_level.is_some());
            assert_eq!(
                request.thinking,
                zeroclaw_api::NATIVE_THINKING_OVERRIDE
                    .try_with(|value| *value)
                    .unwrap()
            );
            Ok(ChatResponse {
                text: Some("wrap-up summary".into()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    #[tokio::test]
    async fn graceful_summary_preserves_every_native_thinking_level_and_budget() {
        use zeroclaw_api::model_provider::ThinkingLevel;
        for level in [
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::Max,
        ] {
            let params = crate::agent::thinking::apply_thinking_level_with_config(
                level,
                &zeroclaw_config::scattered_types::ThinkingConfig {
                    native_thinking: true,
                    ..Default::default()
                },
            );
            let summary = crate::agent::thinking::scope_native_thinking(
                &params,
                run_summary(&NativeSummaryProvider),
            )
            .await
            .unwrap();
            assert!(summary.contains("wrap-up summary"));
        }
    }

    // The graceful summary now routes through the metered provider seam: under a
    // cost-tracking scope its token usage is recorded (before this change the
    // summary recorded nothing).
    #[tokio::test]
    async fn graceful_summary_records_usage_through_the_metered_seam() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = CountingUsageProvider {
            calls: Arc::clone(&calls),
            delay: Duration::ZERO,
        };
        let ctx = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = Arc::clone(&ctx.turn_usage);

        let out = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async { run_summary(&provider).await })
            .await
            .expect("graceful summary should succeed");

        assert!(out.contains("wrap-up summary"), "unexpected summary: {out}");
        // The returned display text must carry both the summary and the visible
        // stop reason — deleting the stop-reason append would leave this green
        // on `wrap-up summary` alone, so the stop-reason assertion pins the
        // user-observed contract.
        assert!(
            out.contains("Turn stopped: reached maximum tool iterations (2)"),
            "stop reason with iteration count must reach returned output: {out}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "provider called once");
        let recorded = *turn_usage.lock();
        assert_eq!(recorded.input_tokens, 100);
        assert_eq!(recorded.output_tokens, 20);
    }

    // The final-summary call's billed work must reach the event ledger, not
    // just the accumulator: the gateway derives done.cost_usd from emitted
    // Usage events, so an unprojected summary silently under-reports the turn.
    #[tokio::test]
    async fn graceful_summary_projects_usage_event_for_gateway_ledger() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = CountingUsageProvider {
            calls: Arc::clone(&calls),
            delay: Duration::ZERO,
        };
        let ctx = ToolLoopCostTrackingContext::usage_only();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);

        let out = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(
                Some(ctx),
                run_summary_with_events(&provider, String::new(), Some(&event_tx), None),
            )
            .await
            .expect("graceful summary should succeed");

        assert!(out.contains("wrap-up summary"), "unexpected summary: {out}");
        let mut usage_events = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::Usage {
                input_tokens,
                output_tokens,
                accepted,
                ..
            } = event
            {
                usage_events.push((input_tokens, output_tokens, accepted));
            }
        }
        // Exactly the summary call's accepted attempt — no more, no less.
        assert_eq!(usage_events, vec![(Some(100), Some(20), true)]);
    }

    // The graceful summary now fails closed on budget exhaustion: it was the one
    // tool-loop provider call that skipped the budget check. A tripped budget
    // (negative limit) makes the seam bail BEFORE spending, so the provider is
    // never called and the cap is surfaced as an error.
    #[tokio::test]
    async fn graceful_summary_carries_estimate_when_provider_omits_input_tokens() {
        let provider = UsageOmittingProvider;
        let ctx = ToolLoopCostTrackingContext::usage_only();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);

        let out = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(
                Some(ctx),
                run_summary_with_events(&provider, String::new(), Some(&event_tx), None),
            )
            .await
            .expect("graceful summary should succeed");

        assert!(out.contains("wrap-up summary"), "unexpected summary: {out}");
        let mut usage_events = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::Usage {
                input_tokens,
                estimated_input_tokens,
                accepted,
                ..
            } = event
            {
                usage_events.push((input_tokens, estimated_input_tokens, accepted));
            }
        }
        // The provider omitted input_tokens; the accepted summary carries a
        // display-only estimate, not a measured count.
        assert_eq!(usage_events.len(), 1, "expected exactly one usage event");
        let (input_tokens, estimated, accepted) = usage_events[0];
        assert_eq!(input_tokens, None, "measured input_tokens must stay None");
        assert!(
            estimated.is_some_and(|est| est > 0),
            "accepted summary must carry a positive estimate, got {estimated:?}"
        );
        assert!(accepted, "summary attempt must be accepted");
    }

    // The graceful summary now fails closed on budget exhaustion: it was the one
    // tool-loop provider call that skipped the budget check. A tripped budget
    // (negative limit) makes the seam bail BEFORE spending, so the provider is
    // never called and the cap is surfaced as an error.
    #[tokio::test]
    async fn graceful_summary_is_budget_gated_and_skips_the_provider_when_over_budget() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = CountingUsageProvider {
            calls: Arc::clone(&calls),
            delay: Duration::ZERO,
        };
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = CostConfig {
            enabled: true,
            daily_limit_usd: -1.0,
            monthly_limit_usd: -1.0,
            ..CostConfig::default()
        };
        let tracker = Arc::new(crate::cost::CostTracker::new(cfg, tmp.path()).unwrap());
        let ctx = ToolLoopCostTrackingContext::new(tracker, Arc::new(HashMap::new()));

        let result = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async { run_summary(&provider).await })
            .await;

        assert!(result.is_err(), "over-budget summary must bail, not spend");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "budget gate must fire before the provider call"
        );
    }

    struct SemanticEmptySummaryProvider;

    #[async_trait]
    impl ModelProvider for SemanticEmptySummaryProvider {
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
            Ok(ChatResponse {
                text: Some("<think>internal reasoning</think>".to_string()),
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    input_tokens: Some(100),
                    output_tokens: Some(20),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: Some("internal reasoning".to_string()),
            })
        }
    }

    impl Attributable for SemanticEmptySummaryProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            "semantic-empty-summary-provider"
        }
    }

    struct FailingSummaryAccounting;
    #[async_trait]
    impl zeroclaw_goal::accounting::GoalOperationAccounting for FailingSummaryAccounting {
        fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
            Ok(zeroclaw_goal::accounting::GoalOperationGuard::new(()))
        }

        async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
            Ok(zeroclaw_goal::task::GoalDispatchStart::new(
                Arc::new(tokio::sync::Mutex::new(())).lock_owned().await,
            ))
        }

        async fn release_unstarted(&self) -> anyhow::Result<()> {
            anyhow::bail!("fixture unexpectedly released an unstarted operation")
        }

        async fn admit(
            &self,
            _: zeroclaw_goal::accounting::GoalOperationRequest,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn settle(
            &self,
            _: zeroclaw_goal::accounting::GoalOperationSettlement,
        ) -> anyhow::Result<()> {
            Err(zeroclaw_goal::accounting::GoalAccountingFailure::settled(
                zeroclaw_goal::GoalAccountingState::OutcomeUnknown,
                &["summary secondary detail".into()],
            )
            .into())
        }
        async fn pricing_complete(&self) -> anyhow::Result<bool> {
            Ok(true)
        }
    }

    struct RefusedSummaryAccounting {
        admits: Arc<AtomicUsize>,
        settlements: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl zeroclaw_goal::accounting::GoalOperationAccounting for RefusedSummaryAccounting {
        fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
            anyhow::bail!("refusal must precede accounting admission")
        }

        async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
            anyhow::bail!("refusal must precede provider dispatch")
        }

        async fn release_unstarted(&self) -> anyhow::Result<()> {
            anyhow::bail!("fixture unexpectedly released an unstarted operation")
        }

        async fn admit(
            &self,
            _: zeroclaw_goal::accounting::GoalOperationRequest,
        ) -> anyhow::Result<()> {
            self.admits.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("refused summary unexpectedly reached admission")
        }

        async fn settle(
            &self,
            _: zeroclaw_goal::accounting::GoalOperationSettlement,
        ) -> anyhow::Result<()> {
            self.settlements.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("refused summary unexpectedly reached settlement")
        }

        async fn pricing_complete(&self) -> anyhow::Result<bool> {
            anyhow::bail!("refused summary unexpectedly queried pricing completeness")
        }
    }

    #[tokio::test]
    async fn graceful_summary_preserves_only_goal_checked_admission_budget_stop() {
        use zeroclaw_api::turn_stop::{TurnStopCode, turn_stop};
        use zeroclaw_goal::accounting::{GOAL_OPERATION_ACCOUNTING, GoalOrdinarySpendRefusal};

        for goal_scoped in [false, true] {
            let directory = tempfile::TempDir::new().unwrap();
            let tracker = Arc::new(
                crate::cost::CostTracker::new(
                    CostConfig {
                        enabled: true,
                        daily_limit_usd: 1.0,
                        monthly_limit_usd: 100.0,
                        ..Default::default()
                    },
                    directory.path(),
                )
                .unwrap(),
            );
            tracker
                .record_usage(crate::cost::types::TokenUsage::new(
                    "seed", 1_000_000, 0, 0, 2.0, 0.0, 0.0,
                ))
                .unwrap();
            let ledger_path = directory.path().join("state/costs.jsonl");
            let before = std::fs::read(&ledger_path).unwrap();
            let calls = Arc::new(AtomicUsize::new(0));
            let provider = CountingUsageProvider {
                calls: Arc::clone(&calls),
                delay: Duration::ZERO,
            };
            let admits = Arc::new(AtomicUsize::new(0));
            let settlements = Arc::new(AtomicUsize::new(0));
            let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
                Arc::new(RefusedSummaryAccounting {
                    admits: Arc::clone(&admits),
                    settlements: Arc::clone(&settlements),
                });
            let context = ToolLoopCostTrackingContext::new(tracker, Arc::new(HashMap::new()));
            let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);
            let error = GOAL_OPERATION_ACCOUNTING
                .scope(
                    goal_scoped.then_some(accountant),
                    TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(context), async {
                        run_summary_with_events(
                            &provider,
                            "completed prefix".into(),
                            Some(&event_tx),
                            None,
                        )
                        .await
                        .unwrap_err()
                    }),
                )
                .await;

            assert_eq!(
                turn_stop(&error).unwrap().code,
                if goal_scoped {
                    TurnStopCode::BudgetExhausted
                } else {
                    TurnStopCode::MaxIterations
                }
            );
            let marker = error
                .chain()
                .find_map(|cause| cause.downcast_ref::<GoalOrdinarySpendRefusal>());
            assert_eq!(marker.is_some(), goal_scoped);
            assert!(marker.is_none_or(GoalOrdinarySpendRefusal::clean_tool_phase));
            assert!(format!("{error:#}").contains("Agent exceeded maximum tool iterations (2)"));
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert_eq!(admits.load(Ordering::SeqCst), 0);
            assert_eq!(settlements.load(Ordering::SeqCst), 0);
            assert!(event_rx.try_recv().is_err());
            assert_eq!(std::fs::read(ledger_path).unwrap(), before);
        }
    }

    #[derive(Debug)]
    struct ForeignSummarySource(anyhow::Error);

    impl std::fmt::Display for ForeignSummarySource {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("foreign summary source")
        }
    }

    impl std::error::Error for ForeignSummarySource {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(self.0.as_ref())
        }
    }

    #[tokio::test]
    async fn graceful_summary_refusal_checks_all_native_phase_accounting_and_timeout_evidence() {
        use zeroclaw_api::turn_stop::{TurnStop, TurnStopCode, tag};
        use zeroclaw_goal::accounting::{
            GOAL_OPERATION_ACCOUNTING, GoalAccountingFailure, GoalOrdinarySpendRefusal,
        };

        let checked = || {
            anyhow::Error::new(GoalOrdinarySpendRefusal::new(
                TurnStop::fatal(TurnStopCode::BudgetExhausted, "ordinary budget exhausted").into(),
                true,
            ))
        };
        assert!(!super::preserve_goal_summary_spend_refusal(
            &checked(),
            false
        ));
        let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            Arc::new(FailingSummaryAccounting);
        GOAL_OPERATION_ACCOUNTING
            .scope(Some(accountant), async {
                let positive =
                    anyhow::Error::new(ForeignSummarySource(checked())).context("summary context");
                assert!(super::preserve_goal_summary_spend_refusal(&positive, false));
                assert!(!super::preserve_goal_summary_spend_refusal(&positive, true));
                let negative = GoalOrdinarySpendRefusal::new(
                    TurnStop::fatal(TurnStopCode::BudgetExhausted, "ordinary budget exhausted")
                        .into(),
                    false,
                );
                let nested = anyhow::Error::new(GoalOrdinarySpendRefusal::new(
                    anyhow::Error::new(ForeignSummarySource(anyhow::Error::new(negative))),
                    true,
                ));
                assert!(!super::preserve_goal_summary_spend_refusal(&nested, false));
                let accounting = anyhow::Error::new(ForeignSummarySource(
                    GoalAccountingFailure::with_operation_source(
                        zeroclaw_goal::GoalAccountingState::Missing,
                        true,
                        checked(),
                    )
                    .into(),
                ));
                assert!(!super::preserve_goal_summary_spend_refusal(
                    &accounting,
                    false
                ));
                let context_accounting = checked().context(GoalAccountingFailure::incomplete(
                    zeroclaw_goal::GoalAccountingState::Invalid,
                    false,
                ));
                assert!(!super::preserve_goal_summary_spend_refusal(
                    &context_accounting,
                    false
                ));
                for code in [
                    TurnStopCode::TurnTimeout,
                    TurnStopCode::StepTimeout,
                    TurnStopCode::MaxIterations,
                    TurnStopCode::Cancelled,
                ] {
                    let terminal = tag(
                        checked(),
                        TurnStop::close_out(code, "decisive terminal stop"),
                    );
                    assert!(!super::preserve_goal_summary_spend_refusal(
                        &terminal, false
                    ));
                }
                for error in [
                    anyhow::Error::new(TurnStop::fatal(
                        TurnStopCode::BudgetExhausted,
                        "ordinary budget exhausted",
                    )),
                    anyhow::Error::msg("ordinary budget exhausted"),
                ] {
                    assert!(!super::preserve_goal_summary_spend_refusal(&error, false));
                }
            })
            .await;
    }

    #[tokio::test]
    async fn graceful_summary_bridges_accounting_metadata_through_stop_wrapper() {
        let provider = SemanticEmptySummaryProvider;
        let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            Arc::new(FailingSummaryAccounting);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);
        let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(Some(accountant), async {
                run_summary_with_events(&provider, "earlier output".into(), Some(&event_tx), None)
                    .await
                    .unwrap_err()
            })
            .await;
        let marker = error
            .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
            .unwrap();
        assert_eq!(
            marker.accounting_state(),
            zeroclaw_goal::GoalAccountingState::OutcomeUnknown
        );
        assert!(!marker.has_pending_operation());
        let stop = zeroclaw_api::turn_stop::turn_stop(&error).unwrap();
        assert_eq!(
            stop.code,
            zeroclaw_api::turn_stop::TurnStopCode::MaxIterations
        );
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<SemanticEmptyTerminalCompletion>())
        );
        let text = format!("{error:#}");
        assert_eq!(text.matches("summary secondary detail").count(), 1);
        let mut usage = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::Usage {
                input_tokens,
                output_tokens,
                accepted,
                ..
            } = event
            {
                usage.push((input_tokens, output_tokens, accepted));
            }
        }
        assert_eq!(usage, vec![(Some(100), Some(20), false)]);
    }

    struct ExhaustedSummaryProvider(Arc<AtomicUsize>);

    #[async_trait]
    impl ModelProvider for ExhaustedSummaryProvider {
        async fn chat_with_system(
            &self,
            _: Option<&str>,
            _: &str,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _: ChatRequest<'_>,
            _: &str,
            _: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ChatResponse {
                text: None,
                tool_calls: Vec::new(),
                usage: Some(TokenUsage {
                    input_tokens: Some(80),
                    output_tokens: Some(5),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
            })
        }
    }

    impl Attributable for ExhaustedSummaryProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            "exhausted-summary-provider"
        }
    }

    #[tokio::test]
    async fn graceful_summary_preserves_exhausted_provider_error_and_rejected_usage() {
        use zeroclaw_api::turn_stop::{TurnStopClass, TurnStopCode};
        use zeroclaw_providers::ReliableRejectedCompletionUsage;
        use zeroclaw_providers::reliable::ReliableModelProvider;

        let calls = Arc::new(AtomicUsize::new(0));
        let provider = ReliableModelProvider::new(
            "reliable",
            vec![(
                "primary".into(),
                Box::new(ExhaustedSummaryProvider(calls.clone())) as Box<dyn ModelProvider>,
            )],
            0,
            1,
        );
        let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
            Arc::new(FailingSummaryAccounting);
        let mut history = vec![
            ChatMessage::user("do the work"),
            ChatMessage::assistant("earlier output"),
        ];
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel(8);
        let error = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .scope(Some(accountant), async {
                finish_after_max_iterations(
                    &mut None,
                    &provider,
                    &mut history,
                    "reliable",
                    "test-model",
                    "test-model",
                    None,
                    &PacingConfig::default(),
                    None,
                    CompletionLimit::LocalIterations(2),
                    "earlier output".into(),
                    "trace-req-test",
                    &LoopKnobs::default(),
                    Some(&event_tx),
                    Some(&delta_tx),
                    None,
                    None,
                    &MultimodalConfig::default(),
                    None,
                    None,
                    None,
                    None,
                    |_, _| ResolvedContextLimits::legacy_fallback(0),
                    &mut false,
                    None,
                    &crate::observability::NoopObserver,
                    None,
                    crate::agent::turn::ToolContextRetention::keep_all(),
                    None,
                    None,
                )
                .await
                .unwrap_err()
            })
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<ReliableRejectedCompletionUsage>())
        );
        let marker = error
            .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
            .unwrap();
        assert_eq!(
            marker.accounting_state(),
            zeroclaw_goal::GoalAccountingState::OutcomeUnknown
        );
        assert!(!marker.has_pending_operation());
        let stop = zeroclaw_api::turn_stop::turn_stop(&error).unwrap();
        assert_eq!(
            (stop.class, stop.code),
            (TurnStopClass::CloseOut, TurnStopCode::MaxIterations)
        );
        assert_eq!(
            format!("{error:#}")
                .matches("summary secondary detail")
                .count(),
            1
        );
        assert_eq!(history.len(), 2);
        assert_eq!(
            (&*history[0].role, &*history[0].content),
            ("user", "do the work")
        );
        assert_eq!(
            (&*history[1].role, &*history[1].content),
            ("assistant", "earlier output")
        );
        assert!(delta_rx.try_recv().is_err());
        let mut usage = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::Usage {
                input_tokens,
                output_tokens,
                provider_ref,
                model,
                accepted,
                ..
            } = event
            {
                usage.push((input_tokens, output_tokens, provider_ref, model, accepted));
            }
        }
        assert_eq!(
            usage,
            vec![(
                Some(80),
                Some(5),
                "primary".into(),
                "test-model".into(),
                false
            )]
        );
    }

    #[tokio::test]
    async fn graceful_summary_rejects_think_only_text_with_rejected_usage_and_typed_cause() {
        let provider = SemanticEmptySummaryProvider;
        let ctx = ToolLoopCostTrackingContext::usage_only();
        let turn_usage = Arc::clone(&ctx.turn_usage);

        let error = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                run_summary(&provider)
                    .await
                    .expect_err("think-only summary cannot be a successful terminal answer")
            })
            .await;

        assert!(
            error
                .chain()
                .any(|cause| cause.is::<SemanticEmptyTerminalCompletion>())
        );
        assert!(
            error
                .to_string()
                .contains("Agent exceeded maximum tool iterations (2)"),
            "the iteration cap remains the caller-visible summary failure: {error}"
        );
        let recorded = *turn_usage.lock();
        assert_eq!(recorded.input_tokens, 100);
        assert_eq!(recorded.output_tokens, 20);
        assert_eq!(recorded.last_input_tokens, 0);
    }

    /// Provider stub that records the exact messages it was dispatched, so a
    /// test can assert on what actually reached the provider. `vision` lets a
    /// test decide whether the provider can see images, which the summary
    /// path consults exactly like the in-loop path.
    #[derive(Default)]
    struct CapturingProvider {
        seen: Arc<std::sync::Mutex<Vec<String>>>,
        vision: bool,
        expected_request: Option<(&'static str, usize)>,
    }

    #[async_trait]
    impl ModelProvider for CapturingProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                vision: self.vision,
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
            Ok(String::new())
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            if let Some((expected_model, token_budget)) = self.expected_request {
                assert_eq!(model, expected_model);
                assert!(request.tools.is_none());
                assert!(
                    crate::agent::history::estimate_history_tokens(request.messages)
                        <= token_budget
                );
            }
            let joined = request
                .messages
                .iter()
                .map(|m| m.content.clone())
                .collect::<Vec<_>>()
                .join("\n");
            self.seen.lock().unwrap().push(joined);
            Ok(ChatResponse {
                text: Some("wrap-up summary".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    impl Attributable for CapturingProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            "capturing-provider"
        }
    }

    #[tokio::test]
    async fn graceful_summary_counts_hook_selected_request_without_repeating_hook() {
        struct SummaryHook(Arc<AtomicUsize>);
        #[async_trait]
        impl crate::hooks::HookHandler for SummaryHook {
            fn name(&self) -> &str {
                "summary-context-hook"
            }
            async fn before_llm_call(
                &self,
                messages: &mut Vec<ChatMessage>,
                model: &mut String,
            ) -> crate::hooks::HookResult<()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                *model = "summary-model".into();
                messages.push(ChatMessage::user("hook context ".repeat(80)));
                crate::hooks::HookResult::Continue(())
            }
        }

        for budget in [512, 1] {
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let provider = CapturingProvider {
                seen: Arc::clone(&seen),
                expected_request: Some(("summary-model", budget)),
                ..Default::default()
            };
            let calls = Arc::new(AtomicUsize::new(0));
            let mut hooks = crate::hooks::HookRunner::new();
            hooks.register(Box::new(SummaryHook(Arc::clone(&calls))));
            let mut history = vec![
                ChatMessage::user("obsolete context ".repeat(800)),
                ChatMessage::assistant("obsolete answer"),
                ChatMessage::user("latest real question"),
                ChatMessage::assistant("latest completed work"),
            ];
            let mut crumb_present = false;
            let result = finish_after_max_iterations(
                &mut None,
                &provider,
                &mut history,
                "custom",
                "original-model",
                "hint:original-model",
                None,
                &PacingConfig::default(),
                None,
                CompletionLimit::ExecutionTree,
                String::new(),
                "summary-hook-context",
                &LoopKnobs::default(),
                None,
                None,
                None,
                None,
                &MultimodalConfig::default(),
                None,
                Some(&hooks),
                None,
                None,
                |provider, model| {
                    assert_eq!(provider, "custom");
                    assert_eq!(model, "summary-model");
                    ResolvedContextLimits {
                        model_context_window: budget,
                        ..ResolvedContextLimits::legacy_fallback(budget)
                    }
                },
                &mut crumb_present,
                None,
                &crate::observability::NoopObserver,
                None,
                crate::agent::turn::ToolContextRetention::keep_all(),
                None,
                None,
            )
            .await;
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(crumb_present);
            assert!(history.iter().any(|m| m.content == "latest real question"));
            assert!(history.iter().any(|m| m.content == "latest completed work"));
            assert!(!history.iter().any(|m| m.content.contains("obsolete")));
            assert!(!history.iter().any(|m| m.content.contains("hook context")));
            let captured = seen.lock().unwrap();
            if budget == 512 {
                assert!(result.unwrap().contains("execution-tree iteration budget"));
                assert_eq!(captured.len(), 1);
                assert!(captured[0].contains("latest real question"));
                assert!(captured[0].contains("hook context"));
                assert!(!captured[0].contains("obsolete"));
            } else {
                let error = result.unwrap_err();
                let exceeded = super::super::context_window_exceeded_from_error(&error)
                    .expect("summary capacity rejection must retain its typed cause");
                assert_eq!(exceeded.model_context_window, budget);
                assert!(exceeded.estimated_tokens > budget);
                assert!(captured.is_empty());
                assert!(
                    !history
                        .iter()
                        .any(|m| m.content.contains("execution-tree iteration budget"))
                );
            }
        }
    }

    #[tokio::test]
    async fn graceful_summary_omits_quarantined_paired_tool_image_before_and_after_trim() {
        struct SummaryRouteHook(Arc<AtomicUsize>);

        #[async_trait]
        impl crate::hooks::HookHandler for SummaryRouteHook {
            fn name(&self) -> &str {
                "summary-route-hook"
            }

            async fn before_llm_call(
                &self,
                messages: &mut Vec<ChatMessage>,
                model: &mut String,
            ) -> crate::hooks::HookResult<()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                *model = "summary-model".into();
                messages.push(ChatMessage::user("hook context ".repeat(20)));
                crate::hooks::HookResult::Continue(())
            }
        }

        const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let image_reference = format!("data:image/png;base64,{PNG_B64}");
        let multimodal_config = MultimodalConfig::default();

        for budget in [4096, 512] {
            let assistant_content = super::super::parse_response::build_native_assistant_history(
                "",
                &[zeroclaw_api::model_provider::ToolCall {
                    id: "toolu_image".into(),
                    name: "shell".into(),
                    arguments: "{}".into(),
                    extra_content: None,
                }],
                None,
            );
            let mut history = vec![
                ChatMessage::user("obsolete context ".repeat(800)),
                ChatMessage::assistant("obsolete answer"),
                ChatMessage::user("capture the screenshot"),
                ChatMessage::assistant(assistant_content),
                ChatMessage::tool(
                    serde_json::json!({
                        "content": "captured screenshot",
                        "tool_call_id": "toolu_image",
                        "attachments": [{"kind": "image", "target": image_reference}],
                    })
                    .to_string(),
                ),
            ];
            let prepared = super::super::vision_route::prepare_messages_for_iteration(
                &history,
                &multimodal_config,
                false,
                None,
            )
            .await
            .expect("tool image prepares");
            let submitted = zeroclaw_providers::multimodal::provider_image_ids(&prepared.messages);
            assert_eq!(
                submitted.len(),
                1,
                "the paired tool image must be provider-visible"
            );

            let mut provider_image_state = super::super::ProviderImageState::default();
            provider_image_state.record_recovery(
                super::super::ProviderImageState::route("custom", "summary-model"),
                &[],
                &submitted,
            );
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let provider = CapturingProvider {
                seen: Arc::clone(&seen),
                vision: true,
                expected_request: Some(("summary-model", budget)),
            };
            let hook_calls = Arc::new(AtomicUsize::new(0));
            let mut hooks = crate::hooks::HookRunner::new();
            hooks.register(Box::new(SummaryRouteHook(Arc::clone(&hook_calls))));
            let mut crumb_present = false;
            let mut memory_preamble = None;

            let out = finish_after_max_iterations(
                &mut memory_preamble,
                &provider,
                &mut history,
                "custom",
                "original-model",
                "original-model",
                None,
                &PacingConfig::default(),
                None,
                CompletionLimit::LocalIterations(2),
                String::new(),
                "summary-quarantined-tool-image",
                &LoopKnobs::default(),
                None,
                None,
                None,
                None,
                &multimodal_config,
                None,
                Some(&hooks),
                None,
                Some(&mut provider_image_state),
                |provider, model| {
                    assert_eq!(provider, "custom");
                    assert_eq!(model, "summary-model");
                    ResolvedContextLimits {
                        model_context_window: budget,
                        ..ResolvedContextLimits::legacy_fallback(budget)
                    }
                },
                &mut crumb_present,
                None,
                &crate::observability::NoopObserver,
                None,
                crate::agent::turn::ToolContextRetention::keep_all(),
                None,
                None,
            )
            .await
            .expect("graceful summary succeeds");

            assert!(out.contains("wrap-up summary"));
            assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
            let captured = seen.lock().unwrap();
            assert!(captured[0].contains("hook context"));
            assert!(
                !captured[0].contains(PNG_B64),
                "the quarantined paired tool image reached the summary provider: {}",
                captured[0]
            );
            assert_eq!(crumb_present, budget == 512);
            assert_eq!(
                history
                    .iter()
                    .any(|message| message.content.contains("obsolete")),
                budget == 4096
            );
        }
    }

    #[tokio::test]
    async fn graceful_summary_prompt_can_make_the_latest_turn_unsatisfiable() {
        for disable_soft_budget in [false, true] {
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let provider = CapturingProvider {
                seen: Arc::clone(&seen),
                vision: false,
                ..Default::default()
            };
            let mut history = vec![
                ChatMessage::user("current question"),
                ChatMessage::assistant("work completed"),
            ];
            // The real turn fits exactly; only the synthetic prompt can exceed it.
            let budget = crate::agent::history::estimate_history_tokens(&history);
            let mut crumb_present = false;
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let error = finish_after_max_iterations(
                &mut None,
                &provider,
                &mut history,
                "custom",
                "test-model",
                "test-model",
                None,
                &PacingConfig::default(),
                None,
                CompletionLimit::LocalIterations(1),
                String::new(),
                "summary-prompt-floor",
                &LoopKnobs::default(),
                Some(&tx),
                None,
                None,
                None,
                &MultimodalConfig::default(),
                None,
                None,
                None,
                None,
                |_, _| ResolvedContextLimits {
                    model_context_window: budget,
                    ..ResolvedContextLimits::legacy_fallback(if disable_soft_budget {
                        0
                    } else {
                        budget
                    })
                },
                &mut crumb_present,
                None,
                &crate::observability::NoopObserver,
                None,
                crate::agent::turn::ToolContextRetention::keep_all(),
                None,
                None,
            )
            .await
            .expect_err("summary prompt must be included in the floor decision");
            let exceeded = super::super::context_window_exceeded_from_error(&error)
                .expect("summary capacity rejection must retain its typed cause");
            assert_eq!(exceeded.model_context_window, budget);
            assert!(exceeded.estimated_tokens > budget);
            assert!(
                seen.lock().unwrap().is_empty(),
                "no oversized summary dispatch"
            );
            assert_eq!(history.len(), 2);
            assert_eq!(history[0].content, "current question");
            assert_eq!(history[1].content, "work completed");
            assert!(!crumb_present);
            let TurnEvent::HistoryTrimmed {
                tokens_after,
                unsatisfiable_floor,
                retained_context,
                ..
            } = rx.try_recv().unwrap()
            else {
                panic!("expected summary floor event");
            };
            assert_eq!(unsatisfiable_floor, Some(true));
            assert!(tokens_after.unwrap() > budget as u64);
            let retained = retained_context.expect("summary floor must preserve retained context");
            assert!(!retained.breadcrumb);
            assert_eq!(retained.retained_messages.len(), 2);
        }
    }

    // The summary request leaves out older turns' tool rows exactly as an
    // ordinary request does, instead of resending output the collapse hid.
    #[tokio::test]
    async fn graceful_summary_sends_the_collapsed_view_of_older_turns() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = CapturingProvider {
            seen: Arc::clone(&seen),
            ..Default::default()
        };
        let mut history = Vec::new();
        for n in 1..=4 {
            history.push(ChatMessage::user(format!("request {n}")));
            history.push(ChatMessage::assistant(format!(
                r#"{{"tool_calls":[{{"id":"call_{n}","name":"shell","arguments":"{{}}"}}]}}"#
            )));
            history.push(ChatMessage::tool(format!(
                r#"{{"tool_call_id":"call_{n}","content":"output of turn {n} {}"}}"#,
                "x".repeat(2_000)
            )));
            history.push(ChatMessage::assistant(format!("answer {n}")));
        }
        let working_history = history.clone();
        let known = std::collections::HashSet::from(["shell".to_string()]);
        let pacing = PacingConfig::default();
        let knobs = LoopKnobs::default();
        let multimodal_config = MultimodalConfig::default();

        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);
        let mut memory_preamble = None;
        let mut crumb_present = false;
        let summary = finish_after_max_iterations(
            &mut memory_preamble,
            &provider,
            &mut history,
            "custom",
            "test-model",
            "test-model",
            None,
            &pacing,
            None,
            CompletionLimit::LocalIterations(2),
            String::new(),
            "trace-collapsed-summary",
            &knobs,
            Some(&event_tx),
            None,
            None,
            None,
            &multimodal_config,
            None,
            None,
            None,
            None,
            |_, _| ResolvedContextLimits::legacy_fallback(0),
            &mut crumb_present,
            None,
            &crate::observability::NoopObserver,
            None,
            crate::agent::turn::ToolContextRetention {
                keep_prior_turns: 1,
                known_tools: &known,
            },
            None,
            None,
        );
        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ToolLoopCostTrackingContext::usage_only()), summary)
            .await
            .expect("graceful summary should succeed");

        // The provider reported no input tokens, so the accepted summary
        // carries an estimate. It is of the collapsed request that was sent,
        // not of the full working history.
        let mut estimates = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::Usage {
                estimated_input_tokens: Some(estimate),
                accepted: true,
                ..
            } = event
            {
                estimates.push(estimate);
            }
        }
        let full = crate::agent::history::estimate_history_tokens(&working_history) as u64;
        assert_eq!(estimates.len(), 1, "one accepted summary estimate");
        assert!(
            estimates[0] < full,
            "estimate {} counts hidden tool output (full history {full})",
            estimates[0]
        );

        let captured = seen.lock().unwrap().join("\n");
        for n in [1, 2] {
            assert!(
                !captured.contains(&format!("output of turn {n}")),
                "turn {n}'s collapsed tool output reached the summary request: {captured}"
            );
            assert!(captured.contains(&format!("answer {n}")), "{captured}");
        }
        for n in [3, 4] {
            assert!(
                captured.contains(&format!("output of turn {n}")),
                "turn {n} is inside the retention window: {captured}"
            );
        }
        assert_eq!(
            history[..working_history.len()]
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            working_history
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            "the working history keeps every row"
        );
    }

    // The summary request must drop declared audio attachments before dispatch,
    // just like an in-loop request. Legacy tool text is not scanned for markers.
    #[tokio::test]
    async fn graceful_summary_drops_declared_tool_audio_attachment() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = CapturingProvider {
            seen: Arc::clone(&seen),
            vision: false,
            ..Default::default()
        };
        let attachments = vec![zeroclaw_api::media::RenderedMarker {
            target: "/tmp/clip.wav".to_string(),
            kind: zeroclaw_api::media::MarkerKind::Audio,
        }];
        let tool_content = serde_json::json!({
            "content": "recorded 3:00 PM",
            "tool_call_id": "toolu_1",
            "attachments": zeroclaw_api::tool_carrier::render_native_attachments(&attachments),
        })
        .to_string();
        let mut history = vec![
            ChatMessage::user("call the tool and tell me what you hear"),
            ChatMessage::assistant(r#"{"tool_calls":[{"id":"toolu_1"}]}"#),
            ChatMessage::tool(tool_content),
        ];
        let pacing = PacingConfig::default();
        let knobs = LoopKnobs::default();
        let multimodal_config = MultimodalConfig::default();

        let out = finish_after_max_iterations(
            &mut None,
            &provider,
            &mut history,
            "custom",
            "test-model",
            "test-model",
            None,
            &pacing,
            None,
            CompletionLimit::LocalIterations(2),
            String::new(),
            "trace-req-audio",
            &knobs,
            None,
            None,
            None,
            None,
            &multimodal_config,
            None,
            None,
            None,
            None,
            |_, _| ResolvedContextLimits::legacy_fallback(0),
            &mut false,
            None,
            &crate::observability::NoopObserver,
            None,
            crate::agent::turn::ToolContextRetention::keep_all(),
            None,
            None,
        )
        .await
        .expect("graceful summary should succeed");

        assert!(out.contains("wrap-up summary"), "unexpected summary: {out}");
        let captured = seen.lock().unwrap().join("\n");
        assert!(
            !captured.contains("/tmp/clip.wav"),
            "declared audio path reached the provider on the max-iteration path: {captured}"
        );
        assert!(
            captured.contains("recorded 3:00 PM"),
            "tool text should survive dropping the audio attachment: {captured}"
        );
    }

    // The summary request is prepared like an in-loop request, so an image a
    // tool DECLARED whose file is not an interpretable image is dropped by
    // the normalizer with a model-facing note: the raw path never reaches
    // the provider, and the model is told the attachment could not be loaded
    // rather than being handed a path to hallucinate over.
    #[tokio::test]
    async fn graceful_summary_drops_unloadable_tool_image_marker() {
        let temp = tempfile::tempdir().expect("temp dir");
        let bogus_image = temp.path().join("shot.txt");
        std::fs::write(&bogus_image, b"not an image").expect("write text bytes");
        let attachments = vec![zeroclaw_api::media::RenderedMarker {
            target: bogus_image.display().to_string(),
            kind: zeroclaw_api::media::MarkerKind::Image,
        }];

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = CapturingProvider {
            seen: Arc::clone(&seen),
            vision: true,
            ..Default::default()
        };
        // A properly paired assistant tool_call + declared native tool-result
        // envelope, so the orphan sweep keeps the exchange intact and the
        // declared attachment reaches the summary preparation as a
        // latest-run tool result.
        let tool_content = serde_json::json!({
            "content": "shot",
            "tool_call_id": "toolu_img",
            "attachments": zeroclaw_api::tool_carrier::render_native_attachments(&attachments),
        })
        .to_string();
        let mut history = vec![
            ChatMessage::user("call the tool and describe the screenshot"),
            ChatMessage::assistant(r#"{"tool_calls":[{"id":"toolu_img"}]}"#),
            ChatMessage::tool(tool_content),
        ];
        let pacing = PacingConfig::default();
        let knobs = LoopKnobs::default();
        let multimodal_config = MultimodalConfig::default();

        let out = finish_after_max_iterations(
            &mut None,
            &provider,
            &mut history,
            "custom",
            "test-model",
            "test-model",
            None,
            &pacing,
            None,
            CompletionLimit::LocalIterations(2),
            String::new(),
            "trace-req-img-drop",
            &knobs,
            None,
            None,
            None,
            None,
            &multimodal_config,
            None,
            None,
            None,
            None,
            |_, _| ResolvedContextLimits::legacy_fallback(0),
            &mut false,
            None,
            &crate::observability::NoopObserver,
            None,
            crate::agent::turn::ToolContextRetention::keep_all(),
            None,
            None,
        )
        .await
        .expect("graceful summary should succeed");

        assert!(out.contains("wrap-up summary"), "unexpected summary: {out}");
        let captured = seen.lock().unwrap().join("\n");
        assert!(
            !captured.contains(&bogus_image.display().to_string()),
            "raw image path reached the provider on the max-iteration path: {captured}"
        );
        assert!(
            !captured.contains("data:image"),
            "the unloadable declared attachment must yield no image: {captured}"
        );
        assert!(
            captured.contains("could not be loaded"),
            "the normalizer's skipped-image note must reach the model: {captured}"
        );
    }

    // A loadable local image and an already-inline data URI, both DECLARED
    // as attachments, reach the summary request as validated inline data
    // URIs: the file is read, MIME-checked and inlined by the normalizer,
    // and the inline attachment passes through byte-identical, so both
    // arrive as the same payload. This pins the normalize decision for the
    // summary path: the summary may see the turn's images.
    #[tokio::test]
    async fn graceful_summary_normalizes_local_and_inline_tool_image_markers() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let temp = tempfile::tempdir().expect("temp dir");
        let png_path = temp.path().join("shot.png");
        std::fs::write(
            &png_path,
            STANDARD.decode(PNG_B64).expect("valid PNG fixture"),
        )
        .expect("write PNG fixture");
        let inline_uri = format!("data:image/png;base64,{PNG_B64}");
        let attachments = vec![
            zeroclaw_api::media::RenderedMarker {
                target: png_path.display().to_string(),
                kind: zeroclaw_api::media::MarkerKind::Image,
            },
            zeroclaw_api::media::RenderedMarker {
                target: inline_uri.to_string(),
                kind: zeroclaw_api::media::MarkerKind::Image,
            },
        ];

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = CapturingProvider {
            seen: Arc::clone(&seen),
            vision: true,
            ..Default::default()
        };
        let tool_content = serde_json::json!({
            "content": "both shots",
            "tool_call_id": "toolu_two",
            "attachments": zeroclaw_api::tool_carrier::render_native_attachments(&attachments),
        })
        .to_string();
        let mut history = vec![
            ChatMessage::user("call the tool and describe both screenshots"),
            ChatMessage::assistant(r#"{"tool_calls":[{"id":"toolu_two"}]}"#),
            ChatMessage::tool(tool_content),
        ];
        let pacing = PacingConfig::default();
        let knobs = LoopKnobs::default();
        let multimodal_config = MultimodalConfig::default();

        let out = finish_after_max_iterations(
            &mut None,
            &provider,
            &mut history,
            "custom",
            "test-model",
            "test-model",
            None,
            &pacing,
            None,
            CompletionLimit::LocalIterations(2),
            String::new(),
            "trace-req-img-inline",
            &knobs,
            None,
            None,
            None,
            None,
            &multimodal_config,
            None,
            None,
            None,
            None,
            |_, _| ResolvedContextLimits::legacy_fallback(0),
            &mut false,
            None,
            &crate::observability::NoopObserver,
            None,
            crate::agent::turn::ToolContextRetention::keep_all(),
            None,
            None,
        )
        .await
        .expect("graceful summary should succeed");

        assert!(out.contains("wrap-up summary"), "unexpected summary: {out}");
        let captured = seen.lock().unwrap().join("\n");
        assert!(
            !captured.contains(&png_path.display().to_string()),
            "the local path must be inlined, not forwarded: {captured}"
        );
        assert!(
            captured.contains("both shots"),
            "the declared body is delivered verbatim: {captured}"
        );
        assert_eq!(
            captured.matches(&inline_uri).count(),
            2,
            "both declared images must arrive inlined as the same payload: {captured}"
        );
    }

    // Legacy control: a tool result whose body embeds image marker syntax
    // with no declaration is never promoted, even when the referenced file
    // is a valid image. Nothing is loaded, no note is appended, and the body
    // is delivered as the legacy path delivers it: the one-shot seam's
    // compatibility sweep replaces the path reference with a placeholder.
    #[tokio::test]
    async fn graceful_summary_does_not_promote_legacy_tool_body_markers() {
        let temp = tempfile::tempdir().expect("temp dir");
        let png_path = temp.path().join("shot.png");
        std::fs::write(&png_path, [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a])
            .expect("write png signature");
        let marker = format!("[{}:{}]", "IMAGE", png_path.display());

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = CapturingProvider {
            seen: Arc::clone(&seen),
            vision: true,
            ..Default::default()
        };
        let tool_content = serde_json::json!({
            "content": format!("saw {marker} in output"),
            "tool_call_id": "toolu_legacy",
        })
        .to_string();
        let mut history = vec![
            ChatMessage::user("call the tool and describe the screenshot"),
            ChatMessage::assistant(r#"{"tool_calls":[{"id":"toolu_legacy"}]}"#),
            ChatMessage::tool(tool_content.clone()),
        ];
        let pacing = PacingConfig::default();
        let knobs = LoopKnobs::default();
        let multimodal_config = MultimodalConfig::default();

        let out = finish_after_max_iterations(
            &mut None,
            &provider,
            &mut history,
            "custom",
            "test-model",
            "test-model",
            None,
            &pacing,
            None,
            CompletionLimit::LocalIterations(2),
            String::new(),
            "trace-req-img-legacy",
            &knobs,
            None,
            None,
            None,
            None,
            &multimodal_config,
            None,
            None,
            None,
            None,
            |_, _| ResolvedContextLimits::legacy_fallback(0),
            &mut false,
            None,
            &crate::observability::NoopObserver,
            None,
            crate::agent::turn::ToolContextRetention::keep_all(),
            None,
            None,
        )
        .await
        .expect("graceful summary should succeed");

        assert!(out.contains("wrap-up summary"), "unexpected summary: {out}");
        let captured = seen.lock().unwrap().join("\n");
        assert!(
            !captured.contains("data:image"),
            "a legacy body marker must not be promoted to an image: {captured}"
        );
        assert!(
            !captured.contains("could not be loaded"),
            "nothing is loaded for a legacy body, so no note is appended: {captured}"
        );
        // A legacy carrier is delivered as its bytes: the body reaches the
        // provider verbatim, quoted marker syntax and raw path included, as
        // text. Nothing infers, sweeps, or strips it. Compare the whole
        // carrier: its JSON escaping doubles a Windows path's backslashes, so
        // the unescaped body never appears in it there.
        assert!(
            captured.contains(&tool_content),
            "the legacy body is delivered verbatim: {captured}"
        );
        assert!(
            !captured.contains(zeroclaw_providers::multimodal::MEDIA_PLACEHOLDER),
            "no seam rewrites a legacy carrier's body: {captured}"
        );
    }

    // A declared count-zero tool result whose body quotes a path marker: the
    // body is text under the attachment-identity contract, and the one-shot
    // dispatch seam behind the graceful summary must deliver it byte for
    // byte instead of replacing the quoted reference with a placeholder.
    // Both carrier shapes are covered: the native envelope and the prompt
    // carrier.
    #[tokio::test]
    async fn graceful_summary_keeps_declared_zero_tool_body_verbatim() {
        let marker = format!("[{}:{}]", "IMAGE", "/tmp/example.png");
        let body = format!("source: {marker} end");

        // Native shape: a properly paired assistant tool_call plus a
        // declared envelope with an empty attachments array, so the orphan
        // sweep keeps the exchange intact.
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = CapturingProvider {
            seen: Arc::clone(&seen),
            vision: true,
            ..Default::default()
        };
        let native_content = serde_json::json!({
            "content": body,
            "tool_call_id": "toolu_quote",
            "attachments": zeroclaw_api::tool_carrier::render_native_attachments(&[]),
        })
        .to_string();
        let mut history = vec![
            ChatMessage::user("call the tool and read the file"),
            ChatMessage::assistant(r#"{"tool_calls":[{"id":"toolu_quote"}]}"#),
            ChatMessage::tool(native_content.clone()),
        ];
        let pacing = PacingConfig::default();
        let knobs = LoopKnobs::default();
        let multimodal_config = MultimodalConfig::default();

        let out = finish_after_max_iterations(
            &mut None,
            &provider,
            &mut history,
            "custom",
            "test-model",
            "test-model",
            None,
            &pacing,
            None,
            CompletionLimit::LocalIterations(2),
            String::new(),
            "trace-req-img-quote",
            &knobs,
            None,
            None,
            None,
            None,
            &multimodal_config,
            None,
            None,
            None,
            None,
            |_, _| ResolvedContextLimits::legacy_fallback(0),
            &mut false,
            None,
            &crate::observability::NoopObserver,
            None,
            crate::agent::turn::ToolContextRetention::keep_all(),
            None,
            None,
        )
        .await
        .expect("graceful summary should succeed");

        assert!(out.contains("wrap-up summary"), "unexpected summary: {out}");
        let captured = seen.lock().unwrap().join("\n");
        assert!(
            captured.contains(&native_content),
            "the declared count-zero native body must arrive byte for byte: {captured}"
        );
        assert!(
            !captured.contains(zeroclaw_providers::multimodal::MEDIA_PLACEHOLDER),
            "no placeholder may be substituted at the seam: {captured}"
        );

        // Prompt shape: a count-zero prompt carrier in a user-role message.
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = CapturingProvider {
            seen: Arc::clone(&seen),
            vision: true,
            ..Default::default()
        };
        let carrier = zeroclaw_api::tool_carrier::render_prompt_tool_carrier(&body, &[]);
        let mut history = vec![
            ChatMessage::user("call the tool and read the file"),
            ChatMessage::user(carrier.clone()),
        ];
        let out = finish_after_max_iterations(
            &mut None,
            &provider,
            &mut history,
            "custom",
            "test-model",
            "test-model",
            None,
            &pacing,
            None,
            CompletionLimit::LocalIterations(2),
            String::new(),
            "trace-req-img-quote-prompt",
            &knobs,
            None,
            None,
            None,
            None,
            &multimodal_config,
            None,
            None,
            None,
            None,
            |_, _| ResolvedContextLimits::legacy_fallback(0),
            &mut false,
            None,
            &crate::observability::NoopObserver,
            None,
            crate::agent::turn::ToolContextRetention::keep_all(),
            None,
            None,
        )
        .await
        .expect("graceful summary should succeed");

        assert!(out.contains("wrap-up summary"), "unexpected summary: {out}");
        let captured = seen.lock().unwrap().join("\n");
        assert!(
            captured.contains(&carrier),
            "the declared count-zero prompt carrier must arrive byte for byte: {captured}"
        );
        assert!(
            !captured.contains(zeroclaw_providers::multimodal::MEDIA_PLACEHOLDER),
            "no placeholder may be substituted at the seam: {captured}"
        );
    }

    // The graceful summary replays history through the metered one-shot seam,
    // whose sanitizers used to rewrite each message as a whole string — so a
    // marker inside an assistant envelope's signed thinking text was replaced
    // while its signature stayed, which Anthropic rejects on replay. The
    // envelope (signed thinking included) must reach the provider
    // byte-for-byte, so the assistant entry is built with the production
    // `build_native_assistant_history` builder the adapters parse back.
    #[tokio::test]
    async fn graceful_summary_replays_signed_thinking_unmodified() {
        let marker = format!("[{}:{}]", "IMAGE", "/tmp/shot.png");
        let reasoning =
            format!(r#"{{"thinking":"check {marker} before answering","signature":"sig_replay"}}"#);
        let assistant_content = super::super::parse_response::build_native_assistant_history(
            "",
            &[zeroclaw_api::model_provider::ToolCall {
                id: "toolu_think".into(),
                name: "shell".into(),
                arguments: "{}".into(),
                extra_content: None,
            }],
            Some(&reasoning),
        );
        let mut history = vec![
            ChatMessage::user("run the tool"),
            ChatMessage::assistant(assistant_content.clone()),
            ChatMessage::tool(
                serde_json::json!({
                    "content": "done",
                    "tool_call_id": "toolu_think",
                })
                .to_string(),
            ),
        ];
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = CapturingProvider {
            seen: Arc::clone(&seen),
            vision: true,
            ..Default::default()
        };
        let pacing = PacingConfig::default();
        let knobs = LoopKnobs::default();
        let multimodal_config = MultimodalConfig::default();

        let out = finish_after_max_iterations(
            &mut None,
            &provider,
            &mut history,
            "custom",
            "test-model",
            "test-model",
            None,
            &pacing,
            None,
            CompletionLimit::LocalIterations(2),
            String::new(),
            "trace-req-signed-thinking",
            &knobs,
            None,
            None,
            None,
            None,
            &multimodal_config,
            None,
            None,
            None,
            None,
            |_, _| ResolvedContextLimits::legacy_fallback(0),
            &mut false,
            None,
            &crate::observability::NoopObserver,
            None,
            crate::agent::turn::ToolContextRetention::keep_all(),
            None,
            None,
        )
        .await
        .expect("graceful summary should succeed");

        assert!(out.contains("wrap-up summary"), "unexpected summary: {out}");
        let captured = seen.lock().unwrap().join("\n");
        assert!(
            captured.contains(&assistant_content),
            "the assistant envelope (signed thinking included) must reach the provider byte-for-byte: {captured}"
        );
        assert!(
            !captured.contains(zeroclaw_providers::multimodal::MEDIA_PLACEHOLDER),
            "nothing in this history is a deliverable marker outside the thinking, so a placeholder anywhere means the reasoning was touched: {captured}"
        );
    }

    // Degrade twin of the signed-thinking replay: `vision: false` is what a
    // reliable wrapper reports whenever any fallback lacks vision — even
    // when the primary that receives the request verifies thinking
    // signatures — so the summary's text-only degrade path must keep the
    // envelope byte-identical too, not just the one-shot seam. The history
    // carries a path-form marker in an earlier user turn so the summary
    // actually takes the carried-over-image degrade branch; the placeholder in
    // the captured request is the probe that it ran.
    #[tokio::test]
    async fn graceful_summary_degrade_replays_signed_thinking_unmodified() {
        let user_marker = format!("[{}:{}]", "IMAGE", "/tmp/degrade.png");
        let marker = format!("[{}:{}]", "IMAGE", "/tmp/shot.png");
        let reasoning =
            format!(r#"{{"thinking":"check {marker} before answering","signature":"sig_replay"}}"#);
        let assistant_content = super::super::parse_response::build_native_assistant_history(
            "",
            &[zeroclaw_api::model_provider::ToolCall {
                id: "toolu_think".into(),
                name: "shell".into(),
                arguments: "{}".into(),
                extra_content: None,
            }],
            Some(&reasoning),
        );
        let mut history = vec![
            ChatMessage::user(format!("run the tool on {user_marker}")),
            ChatMessage::assistant(assistant_content.clone()),
            ChatMessage::tool(
                serde_json::json!({
                    "content": "done",
                    "tool_call_id": "toolu_think",
                })
                .to_string(),
            ),
            ChatMessage::user("continue without images"),
        ];
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = CapturingProvider {
            seen: Arc::clone(&seen),
            vision: false,
            ..Default::default()
        };
        let pacing = PacingConfig::default();
        let knobs = LoopKnobs::default();
        let multimodal_config = MultimodalConfig::default();

        let out = finish_after_max_iterations(
            &mut None,
            &provider,
            &mut history,
            "custom",
            "test-model",
            "test-model",
            None,
            &pacing,
            None,
            CompletionLimit::LocalIterations(2),
            String::new(),
            "trace-req-signed-thinking-degrade",
            &knobs,
            None,
            None,
            None,
            None,
            &multimodal_config,
            None,
            None,
            None,
            None,
            |_, _| ResolvedContextLimits::legacy_fallback(0),
            &mut false,
            None,
            &crate::observability::NoopObserver,
            None,
            crate::agent::turn::ToolContextRetention::keep_all(),
            None,
            None,
        )
        .await
        .expect("graceful summary should succeed");

        assert!(out.contains("wrap-up summary"), "unexpected summary: {out}");
        let captured = seen.lock().unwrap().join("\n");
        assert!(
            captured.contains(&assistant_content),
            "the assistant envelope (signed thinking included) must survive the degrade path byte-for-byte: {captured}"
        );
        assert!(
            captured.contains(zeroclaw_providers::multimodal::MEDIA_PLACEHOLDER),
            "the user-turn marker must be replaced, proving the degrade branch ran: {captured}"
        );
    }

    // ACP and other event-driven clients render message content exclusively
    // from `TurnEvent::Chunk`. The max-iteration exit must emit one, and it
    // must carry only the newly-produced segment — narration from earlier
    // iterations already reached the client through prior chunks, so
    // re-sending `accumulated_display_text` here would duplicate it.
    #[tokio::test]
    async fn graceful_summary_emits_a_turn_event_chunk_with_only_the_new_segment() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = CapturingProvider {
            seen: Arc::clone(&seen),
            vision: false,
            ..Default::default()
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<TurnEvent>(8);

        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel::<StreamDelta>(8);
        let out = run_summary_with_events(
            &provider,
            "earlier narration".to_string(),
            Some(&tx),
            Some(&delta_tx),
        )
        .await
        .expect("graceful summary should succeed");

        assert!(out.contains("wrap-up summary"), "unexpected summary: {out}");

        let mut chunk_deltas = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let TurnEvent::Chunk { delta } = event {
                chunk_deltas.push(delta);
            }
        }
        assert_eq!(
            chunk_deltas.len(),
            1,
            "max-iteration exit must emit exactly one TurnEvent::Chunk"
        );
        let delta = chunk_deltas
            .pop()
            .expect("max-iteration exit must emit a TurnEvent::Chunk");
        assert!(
            delta.contains("wrap-up summary"),
            "chunk must carry the summary text: {delta}"
        );
        assert!(
            delta.contains("Turn stopped: reached maximum tool iterations (2)"),
            "chunk must carry the max-iterations stop reason: {delta}"
        );
        assert!(
            !delta.contains("earlier narration"),
            "chunk must not re-send narration already streamed in earlier iterations: {delta}"
        );
        assert!(matches!(
            delta_rx.recv().await,
            Some(StreamDelta::Text(draft_delta)) if draft_delta == delta
        ));
        assert!(
            delta_rx.try_recv().is_err(),
            "summary must emit one draft delta"
        );
    }

    /// Provider stub returning caller-supplied raw summary text, so a test can
    /// drive the display-hygiene path with think content, terminal markers, or
    /// an internal tool-protocol envelope.
    struct RawTextProvider {
        text: String,
    }

    #[async_trait]
    impl ModelProvider for RawTextProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok(self.text.clone())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Ok(ChatResponse {
                text: Some(self.text.clone()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    impl Attributable for RawTextProvider {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            "raw-text-provider"
        }
    }

    async fn emitted_chunk_for_raw_summary(raw: &str) -> String {
        let provider = RawTextProvider {
            text: raw.to_string(),
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<TurnEvent>(8);
        run_summary_with_events(&provider, "earlier narration".to_string(), Some(&tx), None)
            .await
            .expect("graceful summary should succeed");
        let mut chunk_delta = None;
        while let Ok(event) = rx.try_recv() {
            if let TurnEvent::Chunk { delta } = event {
                chunk_delta = Some(delta);
            }
        }
        chunk_delta.expect("max-iteration exit must emit a TurnEvent::Chunk")
    }

    // The emitted chunk is a live display sink (ACP renders it directly;
    // gateway and RPC forward it unchanged), so the summary must go through
    // the same display-safe contract as the ordinary final response: hidden
    // think content stripped, trailing terminal markers stripped, and an
    // internal tool-protocol envelope suppressed rather than rendered.
    #[tokio::test]
    async fn graceful_summary_chunk_strips_hidden_think_content() {
        let delta =
            emitted_chunk_for_raw_summary("<think>secret chain of thought</think>wrap-up summary")
                .await;
        assert!(
            !delta.contains("secret chain of thought"),
            "hidden think content must not reach the display chunk: {delta}"
        );
        assert!(
            delta.contains("wrap-up summary"),
            "visible summary text must survive: {delta}"
        );
        assert!(
            delta.contains("Turn stopped: reached maximum tool iterations (2)"),
            "chunk must still carry the stop reason: {delta}"
        );
        assert!(
            !delta.contains("earlier narration"),
            "chunk must not re-send earlier narration: {delta}"
        );
    }

    #[tokio::test]
    async fn graceful_summary_chunk_strips_trailing_terminal_marker() {
        let delta = emitted_chunk_for_raw_summary("wrap-up summary<|eom|>").await;
        assert!(
            !delta.contains("eom"),
            "trailing terminal marker must not reach the display chunk: {delta}"
        );
        assert!(
            delta.contains("wrap-up summary"),
            "visible summary text must survive: {delta}"
        );
        assert!(
            delta.contains("Turn stopped: reached maximum tool iterations (2)"),
            "chunk must still carry the stop reason: {delta}"
        );
    }

    // A summary that is only a terminal marker passes the semantic-empty
    // check (which strips think tags, not markers) and is emptied by display
    // cleanup; that exit must carry the same typed stop as the other cap exits.
    #[tokio::test]
    async fn graceful_summary_of_only_a_terminal_marker_is_a_typed_max_iterations_stop() {
        let provider = RawTextProvider {
            text: "<|eom|>".to_string(),
        };
        let error = run_summary(&provider)
            .await
            .expect_err("a marker-only summary is not a terminal answer");
        assert_eq!(
            zeroclaw_api::turn_stop::turn_stop(&error)
                .expect("marker-only exit must carry the typed stop")
                .code,
            zeroclaw_api::turn_stop::TurnStopCode::MaxIterations
        );
        assert_eq!(
            error.to_string(),
            "Agent exceeded maximum tool iterations (2)"
        );
    }

    #[tokio::test]
    async fn graceful_summary_chunk_suppresses_internal_tool_protocol_envelope() {
        let delta = emitted_chunk_for_raw_summary(
            "<tool_call>{\"name\": \"shell\", \"arguments\": {\"command\": \"ls\"}}</tool_call>",
        )
        .await;
        assert!(
            !delta.contains("tool_call"),
            "internal tool-protocol envelope must not be rendered: {delta}"
        );
        assert!(
            !delta.contains("shell"),
            "internal tool-protocol payload must not be rendered: {delta}"
        );
        assert!(
            delta.contains("internal tool-call format error"),
            "suppressed protocol output must fall back to the safe notice: {delta}"
        );
        assert!(
            delta.contains("Turn stopped: reached maximum tool iterations (2)"),
            "chunk must still carry the stop reason: {delta}"
        );
        assert!(
            !delta.contains("earlier narration"),
            "chunk must not re-send earlier narration: {delta}"
        );
    }
}

#[cfg(test)]
mod i18n_message_tests {
    /// The graceful max-iteration shutdown must include the iteration count in
    /// the user-visible message so the operator knows why the agent stopped.
    #[test]
    fn max_iterations_message_includes_count() {
        let msg = crate::i18n::get_required_cli_string_with_args(
            "turn-max-iterations-reached",
            &[("max_iterations", "42")],
        );
        assert!(
            msg.contains("42"),
            "message should contain iteration count: {msg}"
        );
        assert!(
            msg.contains("maximum tool iterations"),
            "message should describe the limit: {msg}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_api::turn_stop::turn_stop;

    #[test]
    fn the_iteration_cap_stop_is_typed_and_says_what_it_always_said() {
        let stop = CompletionLimit::LocalIterations(10).stop();
        assert_eq!(stop.code, TurnStopCode::MaxIterations);
        assert_eq!(
            stop.to_string(),
            "Agent exceeded maximum tool iterations (10)"
        );
        let err: anyhow::Error = stop.into();
        assert_eq!(
            turn_stop(&err)
                .expect("stop must survive the anyhow hop")
                .code,
            TurnStopCode::MaxIterations
        );

        assert_eq!(
            CompletionLimit::LoopDetected.stop().code,
            TurnStopCode::LoopDetector
        );
        let tree = CompletionLimit::ExecutionTree.stop();
        assert_eq!(tree.code, TurnStopCode::MaxIterations);
        assert_eq!(
            tree.to_string(),
            "Agent exhausted the execution-tree iteration budget"
        );
    }

    /// Transcript owners drop the synthetic summary prompt by shape; the shape
    /// must follow what this exit actually writes for every limit kind.
    #[test]
    fn the_summary_prompt_this_exit_writes_is_recognised() {
        use crate::agent::history_trim::{
            MAX_ITERATION_SUMMARY_PROMPT_SUFFIX, is_max_iteration_summary_prompt,
        };
        for limit in [
            CompletionLimit::LocalIterations(10),
            CompletionLimit::ExecutionTree,
            CompletionLimit::LoopDetected,
        ] {
            let prompt = format!(
                "{}{MAX_ITERATION_SUMMARY_PROMPT_SUFFIX}",
                limit.explanation()
            );
            assert!(is_max_iteration_summary_prompt(&prompt), "{prompt}");
        }
    }
}
