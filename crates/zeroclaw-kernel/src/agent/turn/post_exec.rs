//! Store tool outcomes and deliver post-execution notifications.

use super::call_prep::StreamToolCall;
use super::context::TurnCtx;
use super::events::{ProgressEvent, StreamDelta, send_progress};
use super::redact::scrub_credentials;
use crate::agent::tool_execution::{CompletedToolExecution, ToolExecutionOutcome};
use zeroclaw_tool_call_parser::ParsedToolCall;

type OrderedOutcome = Option<(String, Option<String>, ToolExecutionOutcome)>;

/// Save settled outcomes before any notification can suspend the turn.
pub(crate) fn store_executed_outcomes(
    indices: &[usize],
    calls: &[ParsedToolCall],
    outcomes: impl IntoIterator<Item = CompletedToolExecution>,
    ordered_results: &mut [OrderedOutcome],
) -> Vec<(bool, bool)> {
    // Transient notification metadata comes from the executor's provenance.
    // Move the outcomes into history storage without cloning result payloads.
    indices
        .iter()
        .zip(calls)
        .zip(outcomes)
        .map(|((idx, call), completed)| {
            let metadata = (
                completed.executed_tool_name.is_some(),
                completed.loop_refused,
            );
            ordered_results[*idx] = Some((
                call.name.clone(),
                call.tool_call_id.clone(),
                completed.outcome,
            ));
            metadata
        })
        .collect()
}

pub(crate) async fn record_executed_outcomes(
    ctx: &TurnCtx<'_>,
    executable_indices: &[usize],
    executable_calls: &[ParsedToolCall],
    stream_calls: &[Option<StreamToolCall>],
    completed_metadata: &[(bool, bool)],
    ordered_results: &[OrderedOutcome],
    iteration: usize,
) {
    for (((idx, call), stream_call), &(was_executed, loop_refused)) in executable_indices
        .iter()
        .zip(executable_calls)
        .zip(stream_calls)
        .zip(completed_metadata)
    {
        let Some((_, _, outcome)) = &ordered_results[*idx] else {
            continue;
        };
        // The pending ToolCall and terminal ToolResult are emitted by the
        // executor (execute_one_tool) at dispatch and completion time so serial
        // batches interleave call->result per tool. Post-exec only records the
        // outcome to history, logs, hooks, and ordered_results.

        let interrupted = outcome
            .terminal_error
            .as_ref()
            .and_then(crate::agent::goal_delegate::StoppedNotice::from_error);
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(
                module_path!(),
                if was_executed {
                    ::zeroclaw_log::Action::Complete
                } else {
                    ::zeroclaw_log::Action::Note
                }
            )
            .with_category(::zeroclaw_log::EventCategory::Tool)
            .with_outcome(if interrupted.is_some() {
                ::zeroclaw_log::EventOutcome::Unknown
            } else if outcome.success {
                ::zeroclaw_log::EventOutcome::Success
            } else {
                ::zeroclaw_log::EventOutcome::Failure
            })
            .with_duration(u64::try_from(outcome.duration.as_millis()).unwrap_or(u64::MAX))
            .with_attrs(::serde_json::json!({
                "model": ctx.model,
                "iteration": iteration + 1,
                "tool": call.name.clone(),
                "error_reason": outcome.error_reason.as_deref().map(scrub_credentials),
                "output": scrub_credentials(&outcome.output),
                "trace_id": ctx.turn_id,
            })),
            "tool_call_result"
        );

        // ── Hook: after_tool_call (void) ─────────────────
        if let Some(hooks) = ctx.hooks {
            let hook_context = crate::hooks::tool_call_hook_context(ctx.turn_id, iteration, *idx);
            if loop_refused {
                hooks
                    .fire_tool_call_abandoned(&hook_context, &call.name)
                    .await;
            } else {
                let tool_result_obj = crate::tools::ToolResult {
                    success: outcome.success,
                    output: outcome.output.clone().into(),
                    error: None,
                };
                // The prepared arguments travel with the completion call so
                // argument-auditing hooks export what was actually dispatched and
                // never need to retain arguments between the hook phases.
                hooks
                    .fire_after_tool_call_with_context_and_args(
                        &hook_context,
                        &call.name,
                        &call.arguments,
                        &tool_result_obj,
                        outcome.duration,
                    )
                    .await;
            }
        }

        // ── Progress: tool completion ───────────────────────
        send_progress(ctx.on_delta, ProgressEvent::Planning).await;
        if let Some(notice) = interrupted {
            if let Some(tx) = ctx.on_delta {
                let _ = tx
                    .send(StreamDelta::Status(format!("⏸️ {}\n", notice.0)))
                    .await;
            }
        } else if let (Some(tx), Some(stream_call)) = (ctx.on_delta, stream_call) {
            let secs = outcome.duration.as_secs();
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Tool)
                    .with_attrs(::serde_json::json!({"tool": call.name, "secs": secs})),
                "Sending progress complete to draft"
            );
            let _ = tx
                .send(StreamDelta::ToolComplete {
                    tool: call.name.clone(),
                    arguments: std::sync::Arc::clone(&stream_call.arguments),
                    tool_provenance: stream_call.tool_provenance,
                    secs,
                    success: outcome.success,
                    error: outcome.error_reason.as_deref().map(scrub_credentials),
                })
                .await;
        }

        // The SOP ledger retains attempted calls too, including denied or
        // unknown calls with their failed outcomes. This is separate from
        // repetition tracking, which requires actual dispatch provenance.
        if crate::ports::sop::step_capture_active() {
            crate::ports::sop::record_step_tool_call(
                &call.name,
                &call.arguments,
                outcome.success,
                outcome.output.clone(),
                outcome.output_data.clone(),
                outcome.error_reason.as_deref(),
                u64::try_from(outcome.duration.as_millis()).unwrap_or(u64::MAX),
            );
        }
    }
}
