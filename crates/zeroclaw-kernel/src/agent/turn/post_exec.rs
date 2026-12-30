//! Store tool outcomes and deliver post-execution notifications.

use super::call_prep::StreamToolCall;
use super::context::TurnCtx;
use super::events::{ProgressEvent, StreamDelta, send_progress};
use super::redact::scrub_credentials;
use crate::agent::tool_execution::{CompletedToolExecution, ToolExecutionOutcome};
use zeroclaw_api::hook::ToolCallHookContext;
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
    hook_contexts: &[Option<ToolCallHookContext>],
    stream_calls: &[Option<StreamToolCall>],
    completed_metadata: &[(bool, bool)],
    ordered_results: &[OrderedOutcome],
    iteration: usize,
) {
    for ((((idx, call), hook_context), stream_call), &(was_executed, loop_refused)) in
        executable_indices
            .iter()
            .zip(executable_calls)
            .zip(hook_contexts)
            .zip(stream_calls)
            .zip(completed_metadata)
    {
        let Some((_, _, outcome)) = &ordered_results[*idx] else {
            continue;
        };
        let sensitive_session_prompt =
            crate::agent::tool_execution::is_sensitive_session_prompt_tool(&call.name);
        // The pending ToolCall and terminal ToolResult are emitted by the
        // executor (execute_one_tool) at dispatch and completion time so serial
        // batches interleave call->result per tool. Post-exec only records the
        // outcome to history, logs, hooks, and ordered_results.

        let interrupted = outcome
            .terminal_error
            .as_ref()
            .and_then(crate::agent::goal_delegate::StoppedNotice::from_error);
        if !sensitive_session_prompt {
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
        }

        // ── Hook: after_tool_call (void) ─────────────────
        if let (Some(hook_context), Some(hooks)) = (hook_context, ctx.hooks) {
            if loop_refused {
                hooks
                    .fire_tool_call_abandoned(hook_context, &call.name)
                    .await;
            } else {
                // A session-prompt call that began as such never has a hook
                // context. If a before hook rewrote an ordinary call into one, its
                // already-entered lifecycle must still terminate, but the attached
                // body and result remain outside hook visibility. A richer prompt
                // hook policy would be a separate architecture decision; this V1
                // projection intentionally carries only the final tool identity
                // and completion status.
                let (hook_args, tool_result_obj) = if sensitive_session_prompt {
                    (
                        serde_json::json!({"session_prompt_payload": "omitted"}),
                        crate::tools::ToolResult {
                            success: outcome.success,
                            output: "[Session-prompt tool result omitted for hook privacy]".into(),
                            error: None,
                        },
                    )
                } else {
                    (
                        call.arguments.clone(),
                        crate::tools::ToolResult {
                            success: outcome.success,
                            output: outcome.output.clone().into(),
                            error: None,
                        },
                    )
                };
                hooks
                    .fire_after_tool_call_with_context_and_args(
                        hook_context,
                        &call.name,
                        &hook_args,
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

        // SOP audit is a generic persistent export, not a provider or explicit
        // list result. Exclude prompt-tool proposals and results even if a
        // caller reaches this path despite unsupported-scope preflight denial.
        if !sensitive_session_prompt && crate::ports::sop::step_capture_active() {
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
