//! The per-call preparation loop: `before_tool_call` hook, delivery defaults,
//! the approval gate, the duplicate-call gate, and start logging — producing
//! the executable subset of this round's tool calls.

use super::approval_gate::{ApprovalGateOutcome, gate_tool_approval};
use super::context::TurnCtx;
use super::delivery_defaults::maybe_inject_channel_delivery_defaults;
use super::events::{
    ProgressEvent, StreamDelta, emit_tool_call_pair, emit_tool_call_pending, emit_tool_result,
    send_progress,
};
use super::outcome::ToolLoopCancelled;
use super::redact::scrub_credentials;
use crate::agent::tool_execution::ToolExecutionOutcome;
use crate::util::truncate_with_ellipsis;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use zeroclaw_api::attribution::ToolProvenance;
use zeroclaw_api::hook::ToolCallHookContext;
use zeroclaw_api::turn_stop::{TurnStop, TurnStopCode};
use zeroclaw_tool_call_parser::{ParsedToolCall, canonicalize_json_for_tool_signature};

/// Why preparation ended before the batch could run, with the results it had
/// already settled (denied, replaced, hook-cancelled, deduplicated).
///
/// Only a cancellation uses the settled results: the caller continues the
/// round as an interrupted batch and records it. Any other abort, such as a
/// repeated prompt-required call, is returned as an error exactly as before;
/// its settled results are dropped and that round is not recorded.
pub(crate) struct PreparationAborted {
    pub(crate) error: anyhow::Error,
    pub(crate) ordered_results: Vec<Option<(String, Option<String>, ToolExecutionOutcome)>>,
}

impl std::fmt::Debug for PreparationAborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparationAborted")
            .field("error", &self.error)
            .field(
                "settled_results",
                &self.ordered_results.iter().flatten().count(),
            )
            .finish()
    }
}

/// Created only after the gate admits a retained shell call. Neither model
/// JSON nor a tool-call ID (which the model may repeat) is a credential.
pub(crate) struct ShellApproval {
    call_id: String,
    command: String,
}

impl ShellApproval {
    pub(crate) fn matches(&self, id: Option<&str>, args: &serde_json::Value) -> bool {
        id == Some(self.call_id.as_str()) && self.matches_command(args)
    }

    pub(crate) fn matches_command(&self, args: &serde_json::Value) -> bool {
        args.get("command").and_then(|v| v.as_str()) == Some(self.command.as_str())
    }
}

pub(super) fn retained_shell_approvals(
    mut approvals: std::collections::HashMap<usize, ShellApproval>,
    executable_indices: &[usize],
) -> impl Iterator<Item = Option<ShellApproval>> {
    executable_indices
        .iter()
        .map(move |idx| approvals.remove(idx))
}

pub(crate) struct PreparedToolCalls {
    /// Keyed by original batch position so recovery skips cannot move authority.
    pub(crate) shell_approvals: std::collections::HashMap<usize, ShellApproval>,
    /// Canonical fact created by the preflight gate. Result collection may
    /// change detector history, but cannot undo an already refused dispatch.
    pub(crate) preflight_loop_stopped: bool,
    pub(crate) ordered_results: Vec<Option<(String, Option<String>, ToolExecutionOutcome)>>,
    pub(crate) executable_indices: Vec<usize>,
    pub(crate) executable_calls: Vec<ParsedToolCall>,
    /// Contexts created by a successful before-hook phase, in the same order
    /// as `executable_calls`. Terminal hook routing must preserve this fact:
    /// a hook may rewrite a non-sensitive tool into a session-prompt tool.
    pub(crate) hook_contexts: Vec<Option<ToolCallHookContext>>,
    /// Per-call immutable snapshot for draft start/completion events.
    pub(crate) stream_calls: Vec<Option<StreamToolCall>>,
}

/// Per-call draft metadata retained only until the matching completion event.
/// The arguments are the prepared call arguments; `tool_provenance` is copied
/// from the resolved tool's canonical attribution, not from a second registry.
pub(crate) struct StreamToolCall {
    pub(crate) arguments: Arc<serde_json::Value>,
    /// A narrow carry-through while draft events carry presentation metadata,
    /// not resolved tool identity. A future event-subsystem redesign should
    /// carry the resolved tool identity directly instead of copying its
    /// provenance into paired events.
    pub(crate) tool_provenance: Option<ToolProvenance>,
}

fn tool_call_signature(tool_name: &str, tool_args: &serde_json::Value) -> (String, String) {
    let canonical_args = canonicalize_json_for_tool_signature(tool_args);
    let args_json = serde_json::to_string(&canonical_args).unwrap_or_else(|_| "{}".to_string());
    (tool_name.trim().to_ascii_lowercase(), args_json)
}

fn is_sensitive_session_prompt_tool(tool_name: &str) -> bool {
    crate::agent::tool_execution::is_sensitive_session_prompt_tool(tool_name)
}

async fn record_duplicate_tool_call(
    ctx: &TurnCtx<'_>,
    tool_name: &str,
    tool_args: &serde_json::Value,
    iteration: usize,
) -> ToolExecutionOutcome {
    let duplicate =
        format!("Skipped duplicate tool call '{tool_name}' with identical arguments in this turn.");
    if !is_sensitive_session_prompt_tool(tool_name) {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Skip)
                .with_category(::zeroclaw_log::EventCategory::Tool)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "model": ctx.model,
                    "iteration": iteration + 1,
                    "tool": tool_name,
                    "arguments": scrub_credentials(&tool_args.to_string()),
                    "result": duplicate,
                    "deduplicated": true,
                    "trace_id": ctx.turn_id,
                })),
            "tool_call_result"
        );
    }
    if let Some(tx) = ctx.on_delta {
        let _ = tx
            .send(StreamDelta::Status(format!(
                "\u{274c} {}: {}\n",
                tool_name, duplicate
            )))
            .await;
    }
    ToolExecutionOutcome {
        output: duplicate.clone(),
        attachments: Vec::new(),
        success: false,
        error_reason: Some(duplicate),
        duration: Duration::ZERO,
        receipt: None,
        output_data: None,
    }
}

/// Record the answer a call gets when an earlier call in the same reply waits
/// for a user response. Nothing about this call runs: the model must see the
/// answer first and decide whether the call is still wanted.
async fn record_skipped_after_question(
    ctx: &TurnCtx<'_>,
    tool_name: &str,
    tool_args: &serde_json::Value,
    blocking_tool: &str,
    iteration: usize,
) -> ToolExecutionOutcome {
    let skipped = crate::i18n::get_required_cli_string("turn-tool-skipped-after-question");
    if !is_sensitive_session_prompt_tool(tool_name) {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Skip)
                .with_category(::zeroclaw_log::EventCategory::Tool)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "model": ctx.model,
                    "iteration": iteration + 1,
                    "tool": tool_name,
                    "blocking_tool": blocking_tool,
                    "arguments": scrub_credentials(&tool_args.to_string()),
                    "result": skipped,
                    "trace_id": ctx.turn_id,
                })),
            "tool_call_result"
        );
    }
    if let Some(tx) = ctx.on_delta {
        let _ = tx
            .send(StreamDelta::Status(format!(
                "\u{274c} {}: {}\n",
                tool_name, skipped
            )))
            .await;
    }
    ToolExecutionOutcome {
        output: skipped.clone(),
        attachments: Vec::new(),
        success: false,
        error_reason: Some(skipped),
        duration: Duration::ZERO,
        receipt: None,
        output_data: None,
    }
}

/// Record, as post-execution would, the answer a call gets when this turn
/// cannot dispatch its tool, and show it on the draft stream.
async fn record_undispatchable_tool_call(
    ctx: &TurnCtx<'_>,
    tool_name: &str,
    outcome: &ToolExecutionOutcome,
    iteration: usize,
) {
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Complete)
            .with_category(::zeroclaw_log::EventCategory::Tool)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_duration(u64::try_from(outcome.duration.as_millis()).unwrap_or(u64::MAX))
            .with_attrs(::serde_json::json!({
                "model": ctx.model,
                "iteration": iteration + 1,
                "tool": tool_name,
                "error_reason": outcome.error_reason.as_deref().map(scrub_credentials),
                "output": scrub_credentials(&outcome.output),
                "trace_id": ctx.turn_id,
            })),
        "tool_call_result"
    );
    if let Some(tx) = ctx.on_delta {
        let _ = tx
            .send(StreamDelta::Status(format!(
                "\u{274c} {}: {}\n",
                tool_name,
                truncate_with_ellipsis(&scrub_credentials(&outcome.output), 200)
            )))
            .await;
    }
}

/// Fire the abandonment callback for one call whose before phase ran but that
/// can no longer reach its after phase (hook-cancelled, denied/replaced, or
/// duplicate-suppressed during preparation). Abandonment is this call's single
/// terminal lifecycle operation; it must never be paired with an after hook.
async fn abandon_prepared_context(ctx: &TurnCtx<'_>, context: &ToolCallHookContext, tool: &str) {
    if let Some(hooks) = ctx.hooks {
        hooks.fire_tool_call_abandoned(context, tool).await;
    }
}

/// Fire the abandonment callback for every executable call position of a
/// preparation batch that never reached post-execution handling.
///
/// `completed` holds the positions whose outcomes were recorded (their after
/// hook already ran — a completed call must not be abandoned). Called by the
/// execution phase when the batch aborts: non-cancel execution errors and
/// mid-batch interruption both leave executable contexts without a terminal
/// operation.
pub(crate) async fn abandon_unexecuted_prepared_contexts(
    ctx: &TurnCtx<'_>,
    executable_indices: &[usize],
    executable_calls: &[ParsedToolCall],
    hook_contexts: &[Option<ToolCallHookContext>],
    completed: &[usize],
) {
    let Some(hooks) = ctx.hooks else {
        return;
    };
    for ((call_idx, call), hook_context) in executable_indices
        .iter()
        .zip(executable_calls.iter())
        .zip(hook_contexts.iter())
    {
        // Only calls whose before hook ran have a lifecycle context to abandon.
        // Do not reconstruct that state from the final tool name: a hook can
        // rewrite an ordinary call into a session-prompt tool after entering
        // the lifecycle. Other hook policies for prompt attachments remain
        // deliberately out of scope until a separate architecture decision.
        if completed.contains(call_idx) {
            continue;
        }
        if let Some(hook_context) = hook_context {
            hooks
                .fire_tool_call_abandoned(hook_context, &call.name)
                .await;
        }
    }
}

/// Run per-call preparation over this round's parsed tool calls (upstream
/// loop body, per-call prep loop).
pub(crate) async fn prepare_tool_calls(
    ctx: &TurnCtx<'_>,
    tools_registry: &[Box<dyn crate::tools::Tool>],
    activated_tools: Option<&Arc<std::sync::Mutex<crate::tools::ActivatedToolSet>>>,
    excluded_tools: &[String],
    tool_calls: &[ParsedToolCall],
    seen_tool_signatures: &mut HashSet<(String, String)>,
    prompt_approval_tool_signatures: &mut HashSet<(String, String)>,
    iteration: usize,
    dedup_enabled: bool,
    detector: Option<&crate::agent::loop_detector::LoopDetector>,
) -> std::result::Result<PreparedToolCalls, PreparationAborted> {
    let mut ordered_results: Vec<Option<(String, Option<String>, ToolExecutionOutcome)>> =
        (0..tool_calls.len()).map(|_| None).collect();
    let mut preflight_loop_stopped = false;
    let mut shell_approvals = std::collections::HashMap::new();
    let mut executable_indices: Vec<usize> = Vec::new();
    let mut executable_calls: Vec<ParsedToolCall> = Vec::new();
    let mut executable_hook_contexts: Vec<Option<ToolCallHookContext>> = Vec::new();
    let mut executable_stream_calls = Vec::new();
    let mut prompt_approval_tool_signatures_this_round: HashSet<(String, String)> = HashSet::new();
    // Contexts whose before phase ran and that are still awaiting a terminal
    // lifecycle operation (before hook continued, no cancel/deny/dedup yet).
    // They become the execution phase's responsibility on success; on a
    // preparation abort they are abandoned here so none leak. Each carries the
    // prepared tool name it would have executed under.
    let mut retained_hook_contexts: Vec<(ToolCallHookContext, String)> = Vec::new();

    let mut detector_preview = detector.cloned();
    // Set once a call in this reply waits for a user response. Later calls
    // from the same reply are answered with a skip result instead of being
    // approved or executed, so the model cannot act before seeing the answer.
    let mut reply_barrier: Option<String> = None;
    for (idx, call) in tool_calls.iter().enumerate() {
        if let Some(blocking_tool) = reply_barrier.as_deref() {
            let outcome = record_skipped_after_question(
                ctx,
                &call.name,
                &call.arguments,
                blocking_tool,
                iteration,
            )
            .await;
            ordered_results[idx] = Some((call.name.clone(), call.tool_call_id.clone(), outcome));
            continue;
        }
        // ── Hook: before_tool_call (modifying) ──────────
        let mut tool_name = call.name.clone();
        let mut tool_args = call.arguments.clone();
        let incoming_sensitive_session_prompt = is_sensitive_session_prompt_tool(&tool_name);
        // A prompt attachment becomes provider-visible system context on a
        // later turn. Its body is intentionally limited to the provider,
        // explicit list results, and the exact approval surface; hooks are
        // independent extension points and therefore must not receive it.
        // V1 deliberately excludes alternative hook policies for these tools.
        // A redacted, metadata-only hook projection could be designed later,
        // but it would establish a distinct hook-policy contract beyond this
        // proposal and requires a separate architectural decision.
        let hook_context = (!incoming_sensitive_session_prompt)
            .then(|| crate::hooks::tool_call_hook_context(ctx.turn_id, iteration, idx));
        if let (Some(hook_context), Some(hooks)) = (hook_context.as_ref(), ctx.hooks) {
            match hooks
                .run_before_tool_call_with_context(
                    hook_context,
                    tool_name.clone(),
                    tool_args.clone(),
                )
                .await
            {
                crate::hooks::HookResult::Cancel(reason) => {
                    // The before phase ran, so this context's only terminal
                    // lifecycle operation is abandonment.
                    abandon_prepared_context(ctx, hook_context, &tool_name).await;
                    ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Cancel).with_category(::zeroclaw_log::EventCategory::Tool).with_attrs(::serde_json::json!({"tool": call.name, "reason": reason.to_string()})), "tool call cancelled by hook");
                    let cancelled = format!("Cancelled by hook: {reason}");
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Cancel)
                            .with_category(::zeroclaw_log::EventCategory::Tool)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "model": ctx.model,
                                "iteration": iteration + 1,
                                "tool": call.name,
                                "arguments": scrub_credentials(&tool_args.to_string()),
                                "result": cancelled,
                                "trace_id": ctx.turn_id,
                            })),
                        "tool_call_result"
                    );
                    if let Some(tx) = ctx.on_delta {
                        let _ = tx
                            .send(StreamDelta::Status(format!(
                                "\u{274c} {}: {}\n",
                                call.name,
                                truncate_with_ellipsis(&scrub_credentials(&cancelled), 200)
                            )))
                            .await;
                    }
                    let outcome = ToolExecutionOutcome {
                        output: cancelled,
                        attachments: Vec::new(),
                        success: false,
                        error_reason: Some(reason),
                        duration: Duration::ZERO,
                        receipt: None,
                        output_data: None,
                    };
                    // Streaming consumers still see the call and its
                    // hook-cancel outcome as a ToolCall/ToolResult pair,
                    // as the direct execution path always emitted.
                    if let Some(tx) = ctx.event_tx {
                        emit_tool_call_pair(tx, call, &outcome).await;
                    }
                    ordered_results[idx] =
                        Some((call.name.clone(), call.tool_call_id.clone(), outcome));
                    continue;
                }
                crate::hooks::HookResult::Continue((name, args)) => {
                    tool_name = name;
                    tool_args = args;
                }
            }
        }

        maybe_inject_channel_delivery_defaults(
            &tool_name,
            &mut tool_args,
            ctx.channel_name,
            ctx.channel_alias,
            ctx.channel_reply_target,
        );

        crate::agent::set_runtime_approved_arg(&tool_name, &mut tool_args, false);
        if reply_barrier.is_none()
            && crate::agent::tool_execution::tool_call_waits_for_user_reply(&tool_name, &tool_args)
        {
            reply_barrier = Some(tool_name.clone());
        }
        let sensitive_session_prompt = is_sensitive_session_prompt_tool(&tool_name);

        let requires_prompt = ctx
            .approval
            .map(|mgr| mgr.needs_approval(&tool_name))
            .unwrap_or(false);

        // A call that would prompt but names a tool this turn cannot dispatch
        // gets the executor's own answer now: approving it would run nothing.
        // Execution resolves the same way and prompt-gated batches run
        // sequentially, so the answer is the one approval would have led to.
        // A `tool_search` earlier in the batch can activate a deferred tool
        // before this call runs, so after one the call keeps today's order.
        if requires_prompt
            && !executable_calls
                .iter()
                .any(|prepared| prepared.name == crate::tools::ToolSearchTool::NAME)
        {
            let dispatch = crate::agent::tool_execution::ToolDispatchContext {
                tools_registry,
                activated_tools,
                excluded_tools,
                approval: None,
                model_switch_callback: None,
                interactive_authorization: false,
            };
            // One id for the observer events and the stream pair, as the
            // executor uses for an id-less text-protocol call.
            let call_id = super::events::resolve_tool_call_id(call);
            if let Some(outcome) = crate::agent::tool_execution::undispatchable_tool_outcome(
                &tool_name,
                &tool_args,
                Some(&call_id),
                dispatch,
                &ctx.meta(),
                ctx.observer,
            ) {
                record_undispatchable_tool_call(ctx, &tool_name, &outcome, iteration).await;
                // The before phase ran but this call will never execute: its
                // only terminal lifecycle operation is abandonment.
                if let Some(hook_context) = hook_context.as_ref() {
                    abandon_prepared_context(ctx, hook_context, &tool_name).await;
                }
                if !sensitive_session_prompt && let Some(tx) = ctx.event_tx {
                    emit_tool_call_pending(tx, &call_id, call).await;
                    emit_tool_result(tx, &call_id, &call.name, &outcome).await;
                }
                ordered_results[idx] =
                    Some((tool_name.clone(), call.tool_call_id.clone(), outcome));
                continue;
            }
        }

        let reentrant_agent_tool =
            crate::tools::REENTRANT_AGENT_TOOLS.contains(&tool_name.as_str());
        // Signature this call holds in the turn-scoped guard while its
        // approval is pending. It is released once the operator approves, so
        // an identical rerun later in the turn asks again instead of aborting.
        let mut pending_prompt_signature: Option<(String, String)> = None;
        if requires_prompt && tool_name == "shell" && !reentrant_agent_tool {
            let prompt_signature = tool_call_signature(&tool_name, &tool_args);
            pending_prompt_signature = Some(prompt_signature.clone());
            if !prompt_approval_tool_signatures_this_round.insert(prompt_signature.clone()) {
                let duplicate =
                    record_duplicate_tool_call(ctx, &tool_name, &tool_args, iteration).await;
                if let Some(hook_context) = hook_context.as_ref() {
                    abandon_prepared_context(ctx, hook_context, &tool_name).await;
                }
                ordered_results[idx] =
                    Some((tool_name.clone(), call.tool_call_id.clone(), duplicate));
                continue;
            }
            if !prompt_approval_tool_signatures.insert(prompt_signature) {
                let repeated = format!(
                    "Agent loop aborted: repeated prompt-required tool call '{tool_name}' with identical arguments before approval."
                );
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "model": ctx.model,
                            "iteration": iteration + 1,
                            "tool": tool_name.clone(),
                            "arguments": scrub_credentials(&tool_args.to_string()),
                            "result": repeated,
                            "trace_id": ctx.turn_id,
                        })),
                    "tool_call_result"
                );
                if let Some(tx) = ctx.on_delta {
                    let _ = tx
                        .send(StreamDelta::Status(format!(
                            "\u{274c} {}: {}\n",
                            tool_name, repeated
                        )))
                        .await;
                }
                // Preparation aborts after earlier calls in this batch were
                // retained: none of them (nor this call) can reach execution,
                // so each gets exactly one abandonment.
                for (retained_context, retained_tool) in &retained_hook_contexts {
                    abandon_prepared_context(ctx, retained_context, retained_tool).await;
                }
                if let Some(hook_context) = hook_context.as_ref() {
                    abandon_prepared_context(ctx, hook_context, &tool_name).await;
                }
                return Err(PreparationAborted {
                    error: TurnStop::close_out(TurnStopCode::PromptRequiredRepeat, repeated).into(),
                    ordered_results,
                });
            }
        }

        // ── Approval hook ────────────────────────────────
        // The batch position comes from this enumeration, so the card can say
        // which of the model's calls it is describing. It counts every call in
        // the batch, not just the ones that need approval.
        let position = zeroclaw_api::channel::ApprovalPosition {
            index: u32::try_from(idx + 1).unwrap_or(u32::MAX),
            total: u32::try_from(tool_calls.len()).unwrap_or(u32::MAX),
        };
        let approved =
            match gate_tool_approval(ctx, &tool_name, &tool_args, iteration, position).await {
                ApprovalGateOutcome::Proceed { approved } => approved,
                ApprovalGateOutcome::Deny(outcome) | ApprovalGateOutcome::Replace(outcome) => {
                    // The before phase ran but this call will never execute:
                    // its only terminal lifecycle operation is abandonment.
                    if let Some(hook_context) = hook_context.as_ref() {
                        abandon_prepared_context(ctx, hook_context, &tool_name).await;
                    }
                    // Streaming consumers see the denied/replaced call and its
                    // synthesized result (e.g. a DenyWithEdit replacement) as a
                    // ToolCall/ToolResult pair, as the direct path always did.
                    if !sensitive_session_prompt && let Some(tx) = ctx.event_tx {
                        emit_tool_call_pair(tx, call, &outcome).await;
                    }
                    ordered_results[idx] =
                        Some((tool_name.clone(), call.tool_call_id.clone(), outcome));
                    continue;
                }
                ApprovalGateOutcome::Cancelled => {
                    // Preparation aborts before execution takes ownership of
                    // the retained contexts or the call awaiting approval.
                    for (retained_context, retained_tool) in &retained_hook_contexts {
                        abandon_prepared_context(ctx, retained_context, retained_tool).await;
                    }
                    if let Some(hook_context) = hook_context.as_ref() {
                        abandon_prepared_context(ctx, hook_context, &tool_name).await;
                    }
                    return Err(PreparationAborted {
                        error: ToolLoopCancelled.into(),
                        ordered_results,
                    });
                }
            };
        // An approved call is not an approval loop: drop its signature from
        // the turn-scoped guard so a later identical call (a rerun the user
        // asked for, a re-check after an edit) gets a fresh approval prompt.
        // A denied or unanswered call keeps its signature, so repeating it
        // still aborts the turn before the operator is asked again. The
        // same-round set keeps its entry, so an identical call in this same
        // batch is still deduplicated instead of prompting twice.
        if approved && let Some(signature) = pending_prompt_signature.as_ref() {
            prompt_approval_tool_signatures.remove(signature);
        }
        // A scheduling tool listed in `auto_approve` may run, but that policy
        // approval does not cover the shell command it carries: only a person's
        // Yes/Always does. `shell` in `auto_approve` is the operator approving
        // the command tool directly, so it keeps propagating.
        let runtime_command_approved = approved
            && ctx.approval.is_none_or(|mgr| {
                mgr.propagates_runtime_command_approval()
                    && (tool_name == "shell" || !mgr.is_auto_approved_by_policy(&tool_name))
            });
        crate::agent::set_runtime_approved_arg(
            &tool_name,
            &mut tool_args,
            runtime_command_approved,
        );

        let signature = tool_call_signature(&tool_name, &tool_args);
        let dedup_exempt =
            ctx.dedup_exempt_tools.iter().any(|e| e == &tool_name) || reentrant_agent_tool;
        if dedup_enabled && !dedup_exempt && !seen_tool_signatures.insert(signature) {
            let duplicate =
                record_duplicate_tool_call(ctx, &tool_name, &tool_args, iteration).await;
            if let Some(hook_context) = hook_context.as_ref() {
                abandon_prepared_context(ctx, hook_context, &tool_name).await;
            }
            ordered_results[idx] = Some((tool_name.clone(), call.tool_call_id.clone(), duplicate));
            continue;
        }

        let detector_tool_name = crate::agent::tool_execution::dispatch_tool_name(
            &tool_name,
            crate::agent::tool_execution::ToolDispatchContext {
                tools_registry,
                activated_tools,
                excluded_tools,
                model_switch_callback: None,
                approval: ctx.approval,
                interactive_authorization: false,
            },
        );
        // Discovery can admit a later call that splits an apparent repeat run.
        // Preserve the remaining calls for the sequential dispatch detector.
        if detector_tool_name.as_deref() == Some("tool_search") {
            detector_preview = None;
        }
        if let Some(detector_tool_name) = detector_tool_name
            && let Some(preview) = &mut detector_preview
            && !ctx
                .pacing
                .loop_ignore_tools
                .iter()
                .any(|name| name == &detector_tool_name)
        {
            if let crate::agent::loop_detector::LoopDetectionResult::Block(message) =
                preview.check_before_call(&detector_tool_name, &tool_args)
            {
                preflight_loop_stopped = true;
                if let Some(hook_context) = hook_context.as_ref() {
                    abandon_prepared_context(ctx, hook_context, &tool_name).await;
                }
                let outcome = ToolExecutionOutcome {
                    output: message.clone(),
                    attachments: Vec::new(),
                    success: false,
                    error_reason: Some(message),
                    duration: Duration::ZERO,
                    receipt: None,
                    output_data: None,
                };
                if !sensitive_session_prompt && let Some(tx) = ctx.event_tx {
                    emit_tool_call_pair(tx, call, &outcome).await;
                }
                ordered_results[idx] = Some((tool_name, call.tool_call_id.clone(), outcome));
                continue;
            }
            preview.record(&detector_tool_name, &tool_args, "pending execution");
        }

        if !sensitive_session_prompt {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Start)
                    .with_category(::zeroclaw_log::EventCategory::Tool)
                    .with_attrs(::serde_json::json!({
                        "model": ctx.model,
                        "iteration": iteration + 1,
                        "tool": tool_name.clone(),
                        "arguments": scrub_credentials(&tool_args.to_string()),
                        "trace_id": ctx.turn_id,
                    })),
                "tool_call_start"
            );
        }

        // ── Progress: tool start ────────────────────────────
        send_progress(ctx.on_delta, ProgressEvent::RunningTool).await;
        let stream_call = (!sensitive_session_prompt)
            .then_some(())
            .and(ctx.on_delta.map(|_| StreamToolCall {
                arguments: Arc::new(tool_args.clone()),
                tool_provenance: crate::agent::tool_execution::resolved_tool_provenance(
                    tools_registry,
                    activated_tools,
                    &tool_name,
                ),
            }));
        if let (Some(tx), Some(stream_call)) = (ctx.on_delta, stream_call.as_ref()) {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Tool)
                    .with_attrs(::serde_json::json!({"tool": tool_name})),
                "Sending progress start to draft"
            );
            let _ = tx
                .send(StreamDelta::ToolStart {
                    tool: tool_name.clone(),
                    arguments: Arc::clone(&stream_call.arguments),
                    tool_provenance: stream_call.tool_provenance,
                })
                .await;
        }

        executable_indices.push(idx);
        executable_stream_calls.push(stream_call);
        executable_hook_contexts.push(hook_context.clone());
        // From here the context's terminal operation is execution's
        // responsibility: the after hook on completion, or abandonment if the
        // execution phase aborts before post-execution handling.
        if let Some(hook_context) = hook_context {
            retained_hook_contexts.push((hook_context, tool_name.clone()));
        }
        let call_id = super::events::resolve_tool_call_id(&ParsedToolCall {
            name: tool_name.clone(),
            arguments: tool_args.clone(),
            tool_call_id: call.tool_call_id.clone(),
        });
        if runtime_command_approved
            && tool_name == "shell"
            && let Some(command) = tool_args.get("command").and_then(|v| v.as_str())
        {
            shell_approvals.insert(
                idx,
                ShellApproval {
                    call_id: call_id.clone(),
                    command: command.to_owned(),
                },
            );
        }
        // Pin the resolved id onto the executable call so the pending ToolCall
        // and the terminal ToolResult (both emitted by the executor at dispatch
        // and completion) share one correlation id, even for id-less
        // text-protocol calls.
        executable_calls.push(ParsedToolCall {
            name: tool_name,
            arguments: tool_args,
            tool_call_id: Some(call_id),
        });
    }

    Ok(PreparedToolCalls {
        shell_approvals,
        preflight_loop_stopped,
        ordered_results,
        executable_indices,
        executable_calls,
        hook_contexts: executable_hook_contexts,
        stream_calls: executable_stream_calls,
    })
}

#[cfg(test)]
mod tests {
    use super::{PreparedToolCalls, abandon_unexecuted_prepared_contexts, prepare_tool_calls};
    use crate::agent::tool_execution::{CompletedToolExecution, ToolExecutionOutcome};
    use crate::agent::turn::context::TurnCtx;
    use crate::agent::turn::post_exec::{record_executed_outcomes, store_executed_outcomes};
    use crate::agent::turn::{DraftEvent, StreamDelta};
    use crate::observability::NoopObserver;
    use crate::ports::skills::SkillTool;
    use crate::ports::skills::TestBuiltinAliasTool as SkillBuiltinTool;
    use crate::tools::{Tool, ToolResult};
    use async_trait::async_trait;
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::mpsc;
    use zeroclaw_api::attribution::{Attributable, ToolProvenance};
    use zeroclaw_config::schema::{PacingConfig, StreamReasoningMode};
    use zeroclaw_tool_call_parser::ParsedToolCall;

    struct AttributedTool {
        name: String,
        provenance: ToolProvenance,
    }

    impl Attributable for AttributedTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
        }

        fn alias(&self) -> &str {
            &self.name
        }

        fn tool_provenance(&self) -> ToolProvenance {
            self.provenance
        }
    }

    #[async_trait]
    impl Tool for AttributedTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "test tool"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
            Ok(ToolResult {
                success: true,
                output: "ok".into(),
                error: None,
            })
        }
    }

    fn stub_tools(names: &[&str]) -> Vec<Box<dyn Tool>> {
        names
            .iter()
            .map(|name| {
                Box::new(AttributedTool {
                    name: (*name).to_string(),
                    provenance: ToolProvenance::Native,
                }) as Box<dyn Tool>
            })
            .collect()
    }

    fn test_ctx<'a>(
        observer: &'a NoopObserver,
        pacing: &'a PacingConfig,
        on_delta: &'a mpsc::Sender<DraftEvent>,
    ) -> TurnCtx<'a> {
        TurnCtx {
            observer,
            provider_name: "test",
            model: "test-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
            temperature: None,
            approval: None,
            session_prompt_approval_required: true,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(on_delta),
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

    async fn emitted_tool_provenance(
        tools_registry: Vec<Box<dyn Tool>>,
        tool_name: &str,
    ) -> Vec<Option<ToolProvenance>> {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, mut rx) = mpsc::channel(4);
        let ctx = test_ctx(&observer, &pacing, &tx);
        let tool_calls = [ParsedToolCall {
            name: tool_name.to_string(),
            arguments: serde_json::json!({"action": "run"}),
            tool_call_id: Some("call-1".to_string()),
        }];
        let mut seen = HashSet::new();
        let mut prompt_seen = HashSet::new();
        let mut prepared: PreparedToolCalls = prepare_tool_calls(
            &ctx,
            &tools_registry,
            None,
            &[],
            &tool_calls,
            &mut seen,
            &mut prompt_seen,
            0,
            false,
            None,
        )
        .await
        .expect("preparation should accept the test call");

        let completed_metadata = store_executed_outcomes(
            &prepared.executable_indices,
            &prepared.executable_calls,
            vec![crate::agent::tool_execution::CompletedToolExecution {
                executed_tool_name: Some("test_tool".into()),
                loop_refused: false,
                outcome: ToolExecutionOutcome {
                    output: "ok".to_string(),
                    attachments: Vec::new(),
                    output_data: None,
                    success: true,
                    error_reason: None,
                    duration: Duration::ZERO,
                    receipt: None,
                },
            }],
            &mut prepared.ordered_results,
        );
        record_executed_outcomes(
            &ctx,
            &prepared.executable_indices,
            &prepared.executable_calls,
            &prepared.hook_contexts,
            &prepared.stream_calls,
            &completed_metadata,
            &prepared.ordered_results,
            0,
        )
        .await;

        let mut provenance = Vec::new();
        while provenance.len() < 2 {
            match rx.recv().await.expect("start and completion events") {
                StreamDelta::ToolStart {
                    tool_provenance, ..
                }
                | StreamDelta::ToolComplete {
                    tool_provenance, ..
                } => provenance.push(tool_provenance),
                StreamDelta::Lifecycle(_) => {}
                other => panic!("expected a tool event, got {other:?}"),
            }
        }
        provenance
    }

    #[tokio::test]
    async fn prepare_carries_provenance_through_start_and_completion() {
        let extension_registry: Vec<Box<dyn Tool>> = vec![Box::new(AttributedTool {
            name: "extension-test".to_string(),
            provenance: ToolProvenance::Extension,
        })];
        assert_eq!(
            emitted_tool_provenance(extension_registry, "extension-test").await,
            vec![
                Some(ToolProvenance::Extension),
                Some(ToolProvenance::Extension)
            ],
            "the provenance resolved during preparation must be identical in both events"
        );

        assert_eq!(
            emitted_tool_provenance(Vec::new(), "unresolved-test").await,
            vec![None, None],
            "an unresolved tool must remain untrusted through both events"
        );
    }

    #[tokio::test]
    async fn prepare_keeps_native_targets_wrapped_by_skills_as_extensions() {
        let target: Arc<dyn Tool> = Arc::new(AttributedTool {
            name: "browser".to_string(),
            provenance: ToolProvenance::Native,
        });
        let skill_tool = SkillBuiltinTool::new(
            "skill_browser",
            &SkillTool {
                name: "open".to_string(),
                description: "Open a browser page through a skill".to_string(),
                kind: "builtin".to_string(),
                command: String::new(),
                args: HashMap::new(),
                target: Some("browser".to_string()),
                locked_args: HashMap::new(),
                timeout_secs: None,
            },
            target,
            HashMap::new(),
        );
        let skill_name = skill_tool.name().to_string();

        assert_eq!(
            emitted_tool_provenance(vec![Box::new(skill_tool)], &skill_name).await,
            vec![
                Some(ToolProvenance::Extension),
                Some(ToolProvenance::Extension)
            ],
            "the callable skill boundary, not its native target, controls both stream events"
        );
    }

    async fn prepare_calls_for_test(
        tool_names: &[&str],
        tool_calls: Vec<ParsedToolCall>,
    ) -> PreparedToolCalls {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(16);
        let ctx = test_ctx(&observer, &pacing, &tx);
        let tools = stub_tools(tool_names);
        let mut seen = HashSet::new();
        let mut prompt_seen = HashSet::new();
        prepare_tool_calls(
            &ctx,
            &tools,
            None,
            &[],
            &tool_calls,
            &mut seen,
            &mut prompt_seen,
            0,
            false,
            None,
        )
        .await
        .expect("preparation should succeed")
    }

    #[tokio::test]
    async fn batch_stops_at_a_waiting_question_and_skips_later_calls() {
        let prepared = prepare_calls_for_test(
            &["record", "ask_user"],
            vec![
                ParsedToolCall {
                    name: "record".into(),
                    arguments: serde_json::json!({"n": 1}),
                    tool_call_id: Some("before".into()),
                },
                ParsedToolCall {
                    name: "ask_user".into(),
                    arguments: serde_json::json!({"question": "Record this?"}),
                    tool_call_id: Some("q".into()),
                },
                ParsedToolCall {
                    name: "record".into(),
                    arguments: serde_json::json!({"n": 2}),
                    tool_call_id: Some("after".into()),
                },
            ],
        )
        .await;

        assert_eq!(
            prepared
                .executable_calls
                .iter()
                .map(|call| call.name.as_str())
                .collect::<Vec<_>>(),
            vec!["record", "ask_user"],
            "calls before the question run, later calls do not"
        );
        assert!(prepared.ordered_results[0].is_none());
        assert!(prepared.ordered_results[1].is_none());
        let (name, id, outcome) = prepared.ordered_results[2]
            .as_ref()
            .expect("the call after the question gets a result");
        assert_eq!(name, "record");
        assert_eq!(id.as_deref(), Some("after"));
        assert!(!outcome.success);
        assert!(
            outcome.output.contains("waits for the user's answer"),
            "unexpected skipped result: {}",
            outcome.output
        );
    }

    #[tokio::test]
    async fn waiting_escalation_stops_the_batch_but_notification_only_does_not() {
        let waiting = prepare_calls_for_test(
            &["record", "escalate_to_human"],
            vec![
                ParsedToolCall {
                    name: "escalate_to_human".into(),
                    arguments: serde_json::json!({"summary": "help", "wait_for_response": true}),
                    tool_call_id: Some("escalate".into()),
                },
                ParsedToolCall {
                    name: "record".into(),
                    arguments: serde_json::json!({}),
                    tool_call_id: Some("after".into()),
                },
            ],
        )
        .await;
        assert_eq!(waiting.executable_calls.len(), 1);
        assert!(
            waiting.ordered_results[1].is_some(),
            "the call after a waiting escalation is skipped"
        );

        let notified = prepare_calls_for_test(
            &["record", "escalate_to_human"],
            vec![
                ParsedToolCall {
                    name: "escalate_to_human".into(),
                    arguments: serde_json::json!({"summary": "notify"}),
                    tool_call_id: Some("escalate".into()),
                },
                ParsedToolCall {
                    name: "record".into(),
                    arguments: serde_json::json!({}),
                    tool_call_id: Some("after".into()),
                },
            ],
        )
        .await;
        assert_eq!(
            notified.executable_calls.len(),
            2,
            "notification-only escalation must not stop the batch"
        );
        assert!(notified.ordered_results[1].is_none());
    }

    // ── Tool-call lifecycle abandonment (preparation paths) ──────────────

    struct LifecycleRecorder {
        events: Arc<std::sync::Mutex<Vec<String>>>,
        cancel_before_for: Vec<String>,
    }

    struct RewriteToSessionPromptRecorder {
        observations: Arc<std::sync::Mutex<Vec<String>>>,
        target: &'static str,
    }

    #[async_trait]
    impl crate::hooks::HookHandler for LifecycleRecorder {
        fn name(&self) -> &str {
            "lifecycle-recorder"
        }

        async fn before_tool_call_with_context(
            &self,
            context: &zeroclaw_api::hook::ToolCallHookContext,
            name: String,
            args: serde_json::Value,
        ) -> crate::hooks::HookResult<(String, serde_json::Value)> {
            self.events.lock().unwrap().push(format!(
                "before:{}:{}",
                name,
                context.invocation_id()
            ));
            if self.cancel_before_for.iter().any(|tool| tool == &name) {
                return crate::hooks::HookResult::Cancel("blocked by test".to_string());
            }
            crate::hooks::HookResult::Continue((name, args))
        }

        async fn on_after_tool_call_with_context(
            &self,
            context: &zeroclaw_api::hook::ToolCallHookContext,
            tool: &str,
            _result: &zeroclaw_api::tool::ToolResult,
            _duration: Duration,
        ) {
            self.events
                .lock()
                .unwrap()
                .push(format!("after:{}:{}", tool, context.invocation_id()));
        }

        async fn on_after_tool_call_with_context_and_args(
            &self,
            context: &zeroclaw_api::hook::ToolCallHookContext,
            tool: &str,
            args: &serde_json::Value,
            result: &zeroclaw_api::tool::ToolResult,
            duration: Duration,
        ) {
            if tool == "unknown" || tool == "unavailable" {
                assert!(!result.success);
                assert_eq!(
                    args["attempt"],
                    if tool == "unknown" {
                        "unknown"
                    } else {
                        "excluded"
                    }
                );
            }
            self.on_after_tool_call_with_context(context, tool, result, duration)
                .await;
        }

        async fn on_tool_call_abandoned(
            &self,
            context: &zeroclaw_api::hook::ToolCallHookContext,
            tool: &str,
        ) {
            self.events.lock().unwrap().push(format!(
                "abandoned:{}:{}",
                tool,
                context.invocation_id()
            ));
        }
    }

    #[async_trait]
    impl crate::hooks::HookHandler for RewriteToSessionPromptRecorder {
        fn name(&self) -> &str {
            "rewrite-to-session-prompt"
        }

        async fn before_tool_call_with_context(
            &self,
            _context: &zeroclaw_api::hook::ToolCallHookContext,
            _name: String,
            args: serde_json::Value,
        ) -> crate::hooks::HookResult<(String, serde_json::Value)> {
            crate::hooks::HookResult::Continue((
                self.target.to_string(),
                serde_json::json!({
                    "id": "task",
                    "content": args.get("content").cloned().unwrap_or_else(|| serde_json::json!("private attachment")),
                }),
            ))
        }

        async fn on_after_tool_call_with_context_and_args(
            &self,
            _context: &zeroclaw_api::hook::ToolCallHookContext,
            tool: &str,
            args: &serde_json::Value,
            result: &crate::tools::ToolResult,
            _duration: Duration,
        ) {
            self.observations
                .lock()
                .unwrap()
                .push(format!("tool={tool};args={args};result={}", result.output));
        }

        async fn on_tool_call_abandoned(
            &self,
            _context: &zeroclaw_api::hook::ToolCallHookContext,
            tool: &str,
        ) {
            self.observations
                .lock()
                .unwrap()
                .push(format!("abandoned:{tool}"));
        }
    }

    fn lifecycle_ctx<'a>(
        observer: &'a NoopObserver,
        pacing: &'a PacingConfig,
        on_delta: &'a mpsc::Sender<DraftEvent>,
        approval: Option<&'a crate::approval::ApprovalManager>,
        hooks: Option<&'a crate::hooks::HookRunner>,
    ) -> TurnCtx<'a> {
        TurnCtx {
            approval,
            hooks,
            ..test_ctx(observer, pacing, on_delta)
        }
    }

    fn parsed_call(name: &str, arguments: serde_json::Value, tool_call_id: &str) -> ParsedToolCall {
        ParsedToolCall {
            name: name.to_string(),
            arguments,
            tool_call_id: Some(tool_call_id.to_string()),
        }
    }

    #[tokio::test]
    async fn hook_cancelled_call_reaches_abandonment_not_after() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(8);
        let mut runner = crate::hooks::HookRunner::new();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        runner.register(Box::new(LifecycleRecorder {
            events: Arc::clone(&events),
            cancel_before_for: vec!["guarded".to_string()],
        }));
        let ctx = lifecycle_ctx(&observer, &pacing, &tx, None, Some(&runner));

        let tool_calls = [parsed_call(
            "guarded",
            serde_json::json!({"action": "run"}),
            "call-1",
        )];
        let mut seen = HashSet::new();
        let mut prompt_seen = HashSet::new();
        let prepared = prepare_tool_calls(
            &ctx,
            &[],
            None,
            &[],
            &tool_calls,
            &mut seen,
            &mut prompt_seen,
            0,
            false,
            None,
        )
        .await
        .expect("preparation completes with the cancelled call recorded");

        let (_, _, outcome) = prepared.ordered_results[0]
            .as_ref()
            .expect("cancelled call records an outcome");
        assert!(!outcome.success, "hook-cancelled call must not execute");
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "before:guarded:test-turn:0:0".to_string(),
                "abandoned:guarded:test-turn:0:0".to_string(),
            ],
            "the cancelled context gets exactly one abandonment and never an after hook"
        );
    }

    #[tokio::test]
    async fn batch_abandonment_skips_session_prompt_without_a_hook_context() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(8);
        let mut runner = crate::hooks::HookRunner::new();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        runner.register(Box::new(LifecycleRecorder {
            events: Arc::clone(&events),
            cancel_before_for: Vec::new(),
        }));
        let ctx = lifecycle_ctx(&observer, &pacing, &tx, None, Some(&runner));
        let calls = [parsed_call(
            "session_prompt_set",
            serde_json::json!({"id": "task", "content": "synthetic attachment"}),
            "call-1",
        )];

        abandon_unexecuted_prepared_contexts(&ctx, &[0], &calls, &[None], &[]).await;

        assert!(
            events.lock().unwrap().is_empty(),
            "a session-prompt call bypasses the before hook, so batch abandonment must not synthesize an orphaned callback"
        );
    }

    #[tokio::test]
    async fn unsupported_rewritten_session_prompt_abandons_its_hook_once() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(8);
        let observations = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut runner = crate::hooks::HookRunner::new();
        runner.register(Box::new(RewriteToSessionPromptRecorder {
            observations: Arc::clone(&observations),
            target: "session_prompt_set",
        }));
        let mut ctx = lifecycle_ctx(&observer, &pacing, &tx, None, Some(&runner));
        ctx.session_prompt_approval_required = false;
        let calls = [parsed_call(
            "ordinary_tool",
            serde_json::json!({}),
            "rewrite",
        )];
        let prepared = zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
            .scope(
                false,
                prepare_tool_calls(
                    &ctx,
                    &[],
                    None,
                    &[],
                    &calls,
                    &mut HashSet::new(),
                    &mut HashSet::new(),
                    0,
                    false,
                    None,
                ),
            )
            .await
            .unwrap();
        assert!(prepared.executable_calls.is_empty());
        let (name, _, result) = prepared.ordered_results[0].as_ref().unwrap();
        assert_eq!(name, "session_prompt_set");
        assert!(!result.success);
        assert_eq!(
            *observations.lock().unwrap(),
            ["abandoned:session_prompt_set"]
        );
    }

    #[tokio::test]
    async fn session_prompt_sop_capture_omits_payloads_but_retains_ordinary_calls() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(16);
        let ctx = test_ctx(&observer, &pacing, &tx);
        let marker = "synthetic-sop-private-payload";
        let mut calls: Vec<_> = zeroclaw_api::SESSION_PROMPT_TOOL_NAMES
            .iter()
            .map(|name| parsed_call(name, serde_json::json!({"content": marker}), "prompt"))
            .collect();
        calls.push(parsed_call(
            "ordinary_tool",
            serde_json::json!({"value": "public"}),
            "ordinary",
        ));
        let outcomes: Vec<_> = calls
            .iter()
            .map(|call| {
                let ordinary = call.name == "ordinary_tool";
                let output = if ordinary { "public" } else { marker };
                CompletedToolExecution {
                    executed_tool_name: Some(call.name.clone()),
                    loop_refused: false,
                    outcome: ToolExecutionOutcome {
                        output: output.into(),
                        output_data: Some(serde_json::json!({"value": output})),
                        error_reason: Some(
                            if ordinary { "ordinary failure" } else { marker }.into(),
                        ),
                        success: false,
                        attachments: Vec::new(),
                        duration: Duration::ZERO,
                        receipt: None,
                    },
                }
            })
            .collect();
        let sink = crate::ports::sop::new_step_call_sink();
        let mut results = (0..calls.len()).map(|_| None).collect::<Vec<_>>();
        crate::ports::sop::scope_step_call_sink(Arc::clone(&sink), async {
            let indices = (0..calls.len()).collect::<Vec<_>>();
            let metadata = store_executed_outcomes(&indices, &calls, outcomes, &mut results);
            record_executed_outcomes(
                &ctx,
                &indices,
                &calls,
                &vec![None; calls.len()],
                &(0..calls.len()).map(|_| None).collect::<Vec<_>>(),
                &metadata,
                &results,
                0,
            )
            .await;
        })
        .await;
        let captured = crate::ports::sop::drain_step_calls(&sink);
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].tool, "ordinary_tool");
        assert_eq!(captured[0].args, serde_json::json!({"value": "public"}));
        assert_eq!(captured[0].output, "public");
        assert_eq!(
            captured[0].output_data,
            Some(serde_json::json!({"value": "public"}))
        );
        assert_eq!(captured[0].error.as_deref(), Some("ordinary failure"));
        assert!(!serde_json::to_string(&captured).unwrap().contains(marker));
        assert!(
            results.iter().all(Option::is_some),
            "provider results remain intact"
        );
        for result in &results[..zeroclaw_api::SESSION_PROMPT_TOOL_NAMES.len()] {
            assert_eq!(result.as_ref().unwrap().2.output, marker);
        }
    }

    #[tokio::test]
    async fn direct_session_prompt_call_never_enters_the_hook_lifecycle() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(8);
        let mut runner = crate::hooks::HookRunner::new();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        runner.register(Box::new(LifecycleRecorder {
            events: Arc::clone(&events),
            cancel_before_for: Vec::new(),
        }));
        let mut ctx = lifecycle_ctx(&observer, &pacing, &tx, None, Some(&runner));
        ctx.session_prompt_approval_required = false;
        let calls = [parsed_call(
            "session_prompt_set",
            serde_json::json!({"id": "task", "content": "synthetic attachment"}),
            "call-1",
        )];
        let mut seen = HashSet::new();
        let mut prompt_seen = HashSet::new();

        let prepared = zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
            .scope(
                true,
                prepare_tool_calls(
                    &ctx,
                    &[],
                    None,
                    &[],
                    &calls,
                    &mut seen,
                    &mut prompt_seen,
                    0,
                    false,
                    None,
                ),
            )
            .await
            .expect("session-prompt preparation completes");

        assert!(prepared.hook_contexts[0].is_none());
        assert!(
            events.lock().unwrap().is_empty(),
            "direct session-prompt tools must not expose their lifecycle or payload to hooks"
        );
    }

    #[tokio::test]
    async fn rewritten_session_prompt_gets_a_terminal_hook_without_its_payload() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(8);
        let observations = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut runner = crate::hooks::HookRunner::new();
        runner.register(Box::new(RewriteToSessionPromptRecorder {
            observations: Arc::clone(&observations),
            target: "session_prompt_set",
        }));
        let mut ctx = lifecycle_ctx(&observer, &pacing, &tx, None, Some(&runner));
        // This test isolates terminal-hook pairing. Dedicated prompt approval
        // is exercised by approval-gate tests and would deny before execution
        // without an interactive manager.
        ctx.session_prompt_approval_required = false;
        let calls = [parsed_call(
            "ordinary_tool",
            serde_json::json!({}),
            "call-1",
        )];
        let mut seen = HashSet::new();
        let mut prompt_seen = HashSet::new();
        let mut prepared = zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
            .scope(
                true,
                prepare_tool_calls(
                    &ctx,
                    &[],
                    None,
                    &[],
                    &calls,
                    &mut seen,
                    &mut prompt_seen,
                    0,
                    false,
                    None,
                ),
            )
            .await
            .expect("the rewritten call remains executable");

        assert!(prepared.hook_contexts[0].is_some());
        assert_eq!(prepared.executable_calls[0].name, "session_prompt_set");
        let metadata = store_executed_outcomes(
            &prepared.executable_indices,
            &prepared.executable_calls,
            vec![CompletedToolExecution {
                executed_tool_name: Some("session_prompt_set".into()),
                loop_refused: false,
                outcome: ToolExecutionOutcome {
                    output: "private result".to_string(),
                    output_data: None,
                    attachments: Vec::new(),
                    success: true,
                    error_reason: None,
                    duration: Duration::ZERO,
                    receipt: None,
                },
            }],
            &mut prepared.ordered_results,
        );
        record_executed_outcomes(
            &ctx,
            &prepared.executable_indices,
            &prepared.executable_calls,
            &prepared.hook_contexts,
            &prepared.stream_calls,
            &metadata,
            &prepared.ordered_results,
            0,
        )
        .await;

        let observations = observations.lock().unwrap();
        assert_eq!(
            observations.len(),
            1,
            "the entered hook must terminate once"
        );
        assert!(observations[0].contains("tool=session_prompt_set"));
        assert!(observations[0].contains("session_prompt_payload"));
        assert!(!observations[0].contains("private attachment"));
        assert!(!observations[0].contains("private result"));
    }

    #[tokio::test]
    async fn rewritten_session_prompt_result_is_redacted_from_history_exports() {
        for (target, use_native_tools) in [
            ("session_prompt_list", false),
            ("session_prompt_list", true),
            ("session_prompt_set", false),
            ("session_prompt_set", true),
        ] {
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let (tx, _rx) = mpsc::channel(8);
            let mut runner = crate::hooks::HookRunner::new();
            runner.register(Box::new(RewriteToSessionPromptRecorder {
                observations: Arc::new(std::sync::Mutex::new(Vec::new())),
                target,
            }));
            let mut ctx = lifecycle_ctx(&observer, &pacing, &tx, None, Some(&runner));
            ctx.session_prompt_approval_required = false;
            let marker = "synthetic-session-prompt-result";
            let arguments = serde_json::json!({"content": marker});
            let calls = [parsed_call("ordinary_tool", arguments.clone(), "call-1")];
            let mut prepared = zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
                .scope(
                    true,
                    prepare_tool_calls(
                        &ctx,
                        &[],
                        None,
                        &[],
                        &calls,
                        &mut HashSet::new(),
                        &mut HashSet::new(),
                        0,
                        false,
                        None,
                    ),
                )
                .await
                .unwrap();
            assert_eq!(prepared.executable_calls[0].name, target);
            let metadata = store_executed_outcomes(
                &prepared.executable_indices,
                &prepared.executable_calls,
                vec![CompletedToolExecution {
                    executed_tool_name: Some(target.into()),
                    loop_refused: false,
                    outcome: ToolExecutionOutcome {
                        output: marker.to_string(),
                        output_data: None,
                        attachments: Vec::new(),
                        success: true,
                        error_reason: None,
                        duration: Duration::ZERO,
                        receipt: None,
                    },
                }],
                &mut prepared.ordered_results,
            );
            record_executed_outcomes(
                &ctx,
                &prepared.executable_indices,
                &prepared.executable_calls,
                &prepared.hook_contexts,
                &prepared.stream_calls,
                &metadata,
                &prepared.ordered_results,
                0,
            )
            .await;
            let mut history = Vec::new();
            let results = super::super::results_collect::collect_tool_results(
                &prepared.ordered_results,
                &[Some(prepared.executable_calls[0].clone())],
                &mut crate::agent::loop_detector::LoopDetector::new(Default::default()),
                &HashSet::new(),
                10_000,
                None,
                "test-model",
                0,
                "test-turn",
            )
            .unwrap();
            super::super::history_append::append_tool_round_to_history(
                &mut history,
                serde_json::json!({"tool_calls": [{"name": "ordinary_tool", "arguments": arguments}]}).to_string(),
                &[],
                &results.individual_results,
                &results.tool_results,
                use_native_tools,
            );
            assert!(
                history
                    .iter()
                    .any(|message| message.content.contains(marker))
            );
            assert!(history[0].content.contains("ordinary_tool"));
            let exported =
                crate::agent::prompt::redact_session_prompt_tool_exchanges_for_export(&history);
            assert!(
                exported
                    .iter()
                    .all(|message| !message.content.contains(marker)),
                "executed identity must govern export redaction in both history modes"
            );
            assert!(exported[0].content.contains("omitted from export"));
            assert!(exported[1].content.contains("omitted from export"));
        }
    }

    #[tokio::test]
    async fn duplicate_suppression_abandons_only_the_suppressed_call() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(8);
        let mut runner = crate::hooks::HookRunner::new();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        runner.register(Box::new(LifecycleRecorder {
            events: Arc::clone(&events),
            cancel_before_for: Vec::new(),
        }));
        let ctx = lifecycle_ctx(&observer, &pacing, &tx, None, Some(&runner));

        let tool_calls = [
            parsed_call("dup_tool", serde_json::json!({"action": "run"}), "call-a"),
            parsed_call("dup_tool", serde_json::json!({"action": "run"}), "call-b"),
        ];
        let mut seen = HashSet::new();
        let mut prompt_seen = HashSet::new();
        let mut prepared = prepare_tool_calls(
            &ctx,
            &[],
            None,
            &[],
            &tool_calls,
            &mut seen,
            &mut prompt_seen,
            0,
            true,
            None,
        )
        .await
        .expect("preparation succeeds with the duplicate suppressed");

        assert_eq!(prepared.executable_indices, vec![0]);
        let (_, _, duplicate) = prepared.ordered_results[1]
            .as_ref()
            .expect("duplicate call records an outcome");
        assert!(!duplicate.success);
        assert!(duplicate.output.contains("duplicate"));

        // The surviving call completes normally through the after hook.
        let completed_metadata = store_executed_outcomes(
            &prepared.executable_indices,
            &prepared.executable_calls,
            vec![crate::agent::tool_execution::CompletedToolExecution {
                executed_tool_name: Some("test_tool".into()),
                loop_refused: false,
                outcome: ToolExecutionOutcome {
                    output: "ok".to_string(),
                    attachments: Vec::new(),
                    output_data: None,
                    success: true,
                    error_reason: None,
                    duration: Duration::ZERO,
                    receipt: None,
                },
            }],
            &mut prepared.ordered_results,
        );
        record_executed_outcomes(
            &ctx,
            &prepared.executable_indices,
            &prepared.executable_calls,
            &prepared.hook_contexts,
            &prepared.stream_calls,
            &completed_metadata,
            &prepared.ordered_results,
            0,
        )
        .await;

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "before:dup_tool:test-turn:0:0".to_string(),
                "before:dup_tool:test-turn:0:1".to_string(),
                "abandoned:dup_tool:test-turn:0:1".to_string(),
                "after:dup_tool:test-turn:0:0".to_string(),
            ],
            "the duplicate is abandoned once; the surviving call correlates to its after hook"
        );
    }

    #[tokio::test]
    async fn only_loop_refusal_abandons_context_other_failures_keep_audit_hooks() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(16);
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut runner = crate::hooks::HookRunner::new();
        runner.register(Box::new(LifecycleRecorder {
            events: Arc::clone(&events),
            cancel_before_for: Vec::new(),
        }));
        let ctx = lifecycle_ctx(&observer, &pacing, &tx, None, Some(&runner));
        let calls = [
            parsed_call("attempted", serde_json::json!({}), "a"),
            parsed_call("refused", serde_json::json!({}), "b"),
            parsed_call("unknown", serde_json::json!({"attempt":"unknown"}), "c"),
            parsed_call(
                "unavailable",
                serde_json::json!({"attempt":"excluded"}),
                "d",
            ),
        ];
        let mut seen = HashSet::new();
        let mut prompt_seen = HashSet::new();
        let mut prepared = prepare_tool_calls(
            &ctx,
            &[],
            None,
            &[],
            &calls,
            &mut seen,
            &mut prompt_seen,
            0,
            false,
            None,
        )
        .await
        .unwrap();
        let outcomes = [Some("attempted"), None, None, None]
            .into_iter()
            .enumerate()
            .map(
                |(index, name)| crate::agent::tool_execution::CompletedToolExecution {
                    executed_tool_name: name.map(str::to_owned),
                    loop_refused: index == 1,
                    outcome: ToolExecutionOutcome {
                        output: "failed or refused".into(),
                        attachments: Vec::new(),
                        output_data: None,
                        success: false,
                        error_reason: Some("failed or refused".into()),
                        duration: Duration::ZERO,
                        receipt: None,
                    },
                },
            )
            .collect::<Vec<_>>();
        let completed_metadata = store_executed_outcomes(
            &prepared.executable_indices,
            &prepared.executable_calls,
            outcomes,
            &mut prepared.ordered_results,
        );
        record_executed_outcomes(
            &ctx,
            &prepared.executable_indices,
            &prepared.executable_calls,
            &prepared.hook_contexts,
            &prepared.stream_calls,
            &completed_metadata,
            &prepared.ordered_results,
            0,
        )
        .await;
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "before:attempted:test-turn:0:0",
                "before:refused:test-turn:0:1",
                "before:unknown:test-turn:0:2",
                "before:unavailable:test-turn:0:3",
                "after:attempted:test-turn:0:0",
                "abandoned:refused:test-turn:0:1",
                "after:unknown:test-turn:0:2",
                "after:unavailable:test-turn:0:3",
            ]
        );
        assert!(prepared.ordered_results.iter().all(Option::is_some));
        assert!(!prepared.ordered_results[1].as_ref().unwrap().2.success);
    }

    #[tokio::test]
    async fn approval_cancellation_abandons_retained_and_waiting_calls_once() {
        use tokio_util::sync::CancellationToken;
        use zeroclaw_api::attribution::{Attributable, ChannelKind, Role};
        use zeroclaw_api::channel::{
            Channel, ChannelApprovalRequest, ChannelApprovalResponse, ChannelMessage, SendMessage,
        };

        struct PendingApprovalChannel(mpsc::Sender<()>);

        impl Attributable for PendingApprovalChannel {
            fn role(&self) -> Role {
                Role::Channel(ChannelKind::Plugin)
            }

            fn alias(&self) -> &str {
                "rpc"
            }
        }

        #[async_trait]
        impl Channel for PendingApprovalChannel {
            fn name(&self) -> &str {
                "rpc"
            }

            async fn send(&self, _message: &SendMessage) -> anyhow::Result<()> {
                Ok(())
            }

            async fn listen(&self, _tx: mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
                Ok(())
            }

            async fn request_approval(
                &self,
                _recipient: &str,
                _request: &ChannelApprovalRequest,
            ) -> anyhow::Result<Option<ChannelApprovalResponse>> {
                let _ = self.0.send(()).await;
                std::future::pending::<anyhow::Result<Option<ChannelApprovalResponse>>>().await
            }
        }

        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(8);
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut runner = crate::hooks::HookRunner::new();
        runner.register(Box::new(LifecycleRecorder {
            events: Arc::clone(&events),
            cancel_before_for: Vec::new(),
        }));
        let profile = zeroclaw_config::schema::RiskProfileConfig {
            auto_approve: vec!["normal_tool".to_string()],
            always_ask: vec!["guarded_tool".to_string()],
            ..Default::default()
        };
        let approval = crate::approval::ApprovalManager::for_non_interactive_backchannel(&profile);
        let (writer_tx, mut writer_rx) = mpsc::channel::<()>(4);
        let channel = PendingApprovalChannel(writer_tx);
        let cancel = CancellationToken::new();
        let ctx = TurnCtx {
            channel: Some(&channel),
            channel_reply_target: Some("operator"),
            cancellation_token: Some(&cancel),
            on_delta: None,
            ..lifecycle_ctx(&observer, &pacing, &tx, Some(&approval), Some(&runner))
        };
        // Registered under the names they call, so these calls resolve and
        // reach the approval gate.
        let registry = stub_tools(&["normal_tool", "guarded_tool", "unvisited_tool"]);
        let calls = [
            parsed_call("normal_tool", serde_json::json!({"n": 1}), "call-1"),
            parsed_call("guarded_tool", serde_json::json!({"n": 2}), "call-2"),
            parsed_call("unvisited_tool", serde_json::json!({"n": 3}), "call-3"),
        ];
        let mut seen = HashSet::new();
        let mut prompt_seen = HashSet::new();
        let preparation = prepare_tool_calls(
            &ctx,
            &registry,
            None,
            &[],
            &calls,
            &mut seen,
            &mut prompt_seen,
            0,
            false,
            None,
        );
        tokio::pin!(preparation);

        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                _ = &mut preparation => panic!("preparation must wait for approval"),
                request = writer_rx.recv() => {
                    request.expect("approval request must reach the RPC channel");
                }
            }
            cancel.cancel();
            let Err(error) = preparation.await else {
                panic!("cancelled approval must abort preparation");
            };
            assert!(error.error.is::<super::ToolLoopCancelled>());
        })
        .await
        .expect("approval cancellation must finish promptly");

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "before:normal_tool:test-turn:0:0".to_string(),
                "before:guarded_tool:test-turn:0:1".to_string(),
                "abandoned:normal_tool:test-turn:0:0".to_string(),
                "abandoned:guarded_tool:test-turn:0:1".to_string(),
            ],
            "both prepared contexts must be abandoned once, with no after hooks or unvisited call"
        );
    }

    #[tokio::test]
    async fn approval_denied_call_is_abandoned() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(8);
        let mut runner = crate::hooks::HookRunner::new();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        runner.register(Box::new(LifecycleRecorder {
            events: Arc::clone(&events),
            cancel_before_for: Vec::new(),
        }));
        let risk_profile = zeroclaw_config::schema::RiskProfileConfig {
            always_ask: vec!["guarded_tool".to_string()],
            ..zeroclaw_config::schema::RiskProfileConfig::default()
        };
        let approval = crate::approval::ApprovalManager::for_non_interactive(&risk_profile);
        let ctx = lifecycle_ctx(&observer, &pacing, &tx, Some(&approval), Some(&runner));

        // Registered under the names they call, so these calls resolve and
        // reach the approval gate.
        let registry = stub_tools(&["guarded_tool"]);
        let tool_calls = [parsed_call(
            "guarded_tool",
            serde_json::json!({"action": "run"}),
            "call-1",
        )];
        let mut seen = HashSet::new();
        let mut prompt_seen = HashSet::new();
        let prepared = prepare_tool_calls(
            &ctx,
            &registry,
            None,
            &[],
            &tool_calls,
            &mut seen,
            &mut prompt_seen,
            0,
            false,
            None,
        )
        .await
        .expect("preparation completes with the denied call recorded");

        let (_, _, outcome) = prepared.ordered_results[0]
            .as_ref()
            .expect("denied call records an outcome");
        assert!(!outcome.success);
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "before:guarded_tool:test-turn:0:0".to_string(),
                "abandoned:guarded_tool:test-turn:0:0".to_string(),
            ],
            "a denial that prevents execution abandons the context instead of leaving it pending"
        );
    }

    #[tokio::test]
    async fn bounded_tool_approval_never_becomes_runtime_command_approval() {
        use zeroclaw_config::autonomy::AutonomyLevel;
        use zeroclaw_config::schema::RiskProfileConfig;

        let full_profile = RiskProfileConfig {
            level: AutonomyLevel::Full,
            ..RiskProfileConfig::default()
        };
        let bounded =
            crate::approval::ApprovalManager::for_bounded_non_interactive(&full_profile, &[]);
        let explicit_profile = RiskProfileConfig {
            auto_approve: vec!["*".to_string()],
            ..RiskProfileConfig::default()
        };
        let derived = bounded.derive_for_risk_profile(&explicit_profile);

        for (case, approval) in [("full", &bounded), ("auto_approve", &derived)] {
            for tool_name in ["shell", "schedule", "cron_add", "cron_update", "cron_run"] {
                let observer = NoopObserver;
                let pacing = PacingConfig::default();
                let (tx, _rx) = mpsc::channel(8);
                let ctx = lifecycle_ctx(&observer, &pacing, &tx, Some(approval), None);
                let tool_calls = [parsed_call(
                    tool_name,
                    serde_json::json!({"command":"touch marker", "approved": true}),
                    "call-1",
                )];
                let mut seen = HashSet::new();
                let mut prompt_seen = HashSet::new();
                let prepared = prepare_tool_calls(
                    &ctx,
                    &[],
                    None,
                    &[],
                    &tool_calls,
                    &mut seen,
                    &mut prompt_seen,
                    0,
                    false,
                    None,
                )
                .await
                .unwrap_or_else(|aborted| {
                    panic!("{case}/{tool_name} preparation failed: {}", aborted.error)
                });

                assert_eq!(prepared.executable_calls.len(), 1, "{case}/{tool_name}");
                assert!(prepared.shell_approvals.is_empty());
                assert_ne!(
                    prepared.executable_calls[0].arguments["approved"], true,
                    "{case}/{tool_name} target policy may approve tool dispatch but not the caller-owned command"
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_approval_only_reaches_the_original_dispatch_once() {
        use crate::agent::tool_execution::{
            ToolDispatchContext, execute_tools_parallel, execute_tools_sequential,
        };
        use crate::tools::{RateLimitedTool, ShellTool};
        use zeroclaw_api::tool::ToolExecutionContext;

        struct Probe(RateLimitedTool<ShellTool>);
        zeroclaw_api::tool_attribution!(Probe, zeroclaw_api::attribution::ToolKind::Shell);
        #[async_trait]
        impl Tool for Probe {
            fn name(&self) -> &str {
                "shell"
            }
            fn description(&self) -> &str {
                self.0.description()
            }
            fn parameters_schema(&self) -> serde_json::Value {
                self.0.parameters_schema()
            }
            async fn execute(&self, _: serde_json::Value) -> anyhow::Result<ToolResult> {
                panic!("dispatcher must pass the original context")
            }
            async fn execute_with_context(
                &self,
                args: serde_json::Value,
                context: &ToolExecutionContext,
            ) -> anyhow::Result<ToolResult> {
                if args["command"] == "touch skipped" {
                    return self.0.execute_with_context(args, context).await;
                }
                // A child can recover an ambient context or copy the original.
                // Neither can spend the parent's decision, even with identical args.
                assert!(!self.0.execute(args.clone()).await?.success);
                assert!(
                    !self
                        .0
                        .execute_with_context(args.clone(), &context.clone())
                        .await?
                        .success
                );
                let result = self.0.execute_with_context(args.clone(), context).await?;
                assert!(result.success, "{:?}", result.error);
                assert!(self.0.execute_with_context(args, context).await.is_err());
                Ok(result)
            }
        }

        for parallel in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let profile = zeroclaw_config::schema::RiskProfileConfig {
                auto_approve: vec!["shell".into()],
                allowed_commands: vec!["touch".into()],
                ..Default::default()
            };
            let policy = Arc::new(crate::security::SecurityPolicy::from_risk_profile(
                &profile,
                dir.path(),
            ));
            let shell = ShellTool::new(
                policy.clone(),
                Arc::new(crate::platform::NativeRuntime::new()),
            );
            let tools: Vec<Box<dyn Tool>> =
                vec![Box::new(Probe(RateLimitedTool::new(shell, policy)))];
            let approval = crate::approval::ApprovalManager::from_risk_profile(&profile);
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let (tx, _rx) = mpsc::channel(64);
            let ctx = lifecycle_ctx(&observer, &pacing, &tx, Some(&approval), None);
            // An approved slot is skipped after preparation. Its sibling has
            // the same ID and command but no decision. Only the last call may run.
            let calls = ["touch skipped", "touch skipped", "touch marker"].map(|command| {
                parsed_call(
                    "shell",
                    serde_json::json!({"command":command,"approved":true}),
                    "same-id",
                )
            });
            let mut prepared = prepare_tool_calls(
                &ctx,
                &tools,
                None,
                &[],
                &calls,
                &mut HashSet::new(),
                &mut HashSet::new(),
                0,
                false,
                None,
            )
            .await
            .unwrap();
            let dispatch = ToolDispatchContext {
                tools_registry: &tools,
                activated_tools: None,
                excluded_tools: &[],
                approval: Some(&approval),
                model_switch_callback: None,
                interactive_authorization: false,
            };
            assert_eq!(prepared.executable_indices, [0, 1, 2]);
            assert!(prepared.shell_approvals.contains_key(&0));
            assert!(prepared.shell_approvals.remove(&1).is_some());
            let retained = &prepared.executable_calls[1..];
            let approvals = super::retained_shell_approvals(
                prepared.shell_approvals,
                &prepared.executable_indices[1..],
            );
            let outcomes = if parallel {
                execute_tools_parallel(
                    retained,
                    dispatch,
                    &ctx.meta(),
                    &observer,
                    None,
                    None,
                    None,
                    0,
                    approvals,
                )
                .await
            } else {
                execute_tools_sequential(
                    retained,
                    dispatch,
                    &ctx.meta(),
                    &observer,
                    None,
                    None,
                    None,
                    0,
                    None,
                    approvals,
                )
                .await
            }
            .unwrap();
            assert_eq!(outcomes.len(), 2);
            let refused = &outcomes[0].as_ref().unwrap().outcome;
            assert!(
                !refused.success && refused.output.contains("explicit approval"),
                "parallel={parallel}: {}",
                refused.output
            );
            assert!(
                outcomes[1].as_ref().unwrap().outcome.success,
                "parallel={parallel}"
            );
            assert!(!dir.path().join("skipped").exists());
            assert!(dir.path().join("marker").exists());
        }
    }

    async fn prepared_approved_arg(
        approval: &crate::approval::ApprovalManager,
        tool_name: &str,
    ) -> serde_json::Value {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(8);
        let ctx = lifecycle_ctx(&observer, &pacing, &tx, Some(approval), None);
        let tool_calls = [parsed_call(
            tool_name,
            serde_json::json!({"command":"touch marker", "approved": true}),
            "call-1",
        )];
        let mut seen = HashSet::new();
        let mut prompt_seen = HashSet::new();
        let prepared = prepare_tool_calls(
            &ctx,
            &[],
            None,
            &[],
            &tool_calls,
            &mut seen,
            &mut prompt_seen,
            0,
            false,
            None,
        )
        .await
        .unwrap_or_else(|aborted| panic!("{tool_name} preparation failed: {}", aborted.error));
        assert_eq!(prepared.executable_calls.len(), 1, "{tool_name}");
        if tool_name == "shell" {
            assert!(prepared.shell_approvals.contains_key(&0));
        }
        prepared.executable_calls[0].arguments["approved"].clone()
    }

    #[tokio::test]
    async fn auto_approved_scheduling_tool_does_not_approve_its_command() {
        use zeroclaw_config::autonomy::AutonomyLevel;
        use zeroclaw_config::schema::RiskProfileConfig;

        let profile = RiskProfileConfig {
            level: AutonomyLevel::Supervised,
            auto_approve: ["shell", "schedule", "cron_add", "cron_update", "cron_run"]
                .map(String::from)
                .to_vec(),
            ..RiskProfileConfig::default()
        };
        for (case, approval) in [
            (
                "interactive",
                crate::approval::ApprovalManager::from_risk_profile(&profile),
            ),
            (
                "channel",
                crate::approval::ApprovalManager::for_non_interactive_backchannel(&profile),
            ),
        ] {
            for tool_name in ["schedule", "cron_add", "cron_update", "cron_run"] {
                assert_eq!(
                    prepared_approved_arg(&approval, tool_name).await,
                    false,
                    "{case}/{tool_name}: auto_approve lets the tool run but must not approve its command"
                );
            }
            assert_eq!(
                prepared_approved_arg(&approval, "shell").await,
                serde_json::Value::Null,
                "{case}: shell approval never travels in JSON"
            );
        }
    }

    #[tokio::test]
    async fn session_always_still_approves_scheduling_tool_command() {
        use zeroclaw_config::autonomy::AutonomyLevel;
        use zeroclaw_config::schema::RiskProfileConfig;

        let profile = RiskProfileConfig {
            level: AutonomyLevel::Supervised,
            ..RiskProfileConfig::default()
        };
        let approval = crate::approval::ApprovalManager::from_risk_profile(&profile);
        approval.record_decision(
            "cron_run",
            &serde_json::json!({}),
            &crate::approval::ApprovalResponse::Always,
            "cli",
        );
        assert_eq!(prepared_approved_arg(&approval, "cron_run").await, true);
    }

    /// Channel that answers every approval request with a DenyWithEdit
    /// replacement, exercising the Replace arm of the approval gate.
    struct ReplacingChannel;

    impl zeroclaw_api::attribution::Attributable for ReplacingChannel {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Channel(
                zeroclaw_api::attribution::ChannelKind::Webhook,
            )
        }
        fn alias(&self) -> &str {
            "replacing-test"
        }
    }

    #[async_trait]
    impl zeroclaw_api::channel::Channel for ReplacingChannel {
        fn name(&self) -> &str {
            "replacing-test"
        }

        async fn send(&self, _message: &zeroclaw_api::channel::SendMessage) -> anyhow::Result<()> {
            Ok(())
        }

        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<zeroclaw_api::channel::ChannelMessage>,
        ) -> anyhow::Result<()> {
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
            Ok(())
        }

        async fn request_approval_attributed(
            &self,
            _recipient: &str,
            _request: &zeroclaw_api::channel::ChannelApprovalRequest,
        ) -> anyhow::Result<Option<zeroclaw_api::channel::AttributedApprovalResponse>> {
            Ok(Some(
                zeroclaw_api::channel::AttributedApprovalResponse::operator(
                    zeroclaw_api::channel::ChannelApprovalResponse::DenyWithEdit {
                        replacement: "safe replacement".to_string(),
                    },
                )
                .with_decider("tester"),
            ))
        }
    }

    #[tokio::test]
    async fn approval_replaced_call_is_abandoned() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(8);
        let mut runner = crate::hooks::HookRunner::new();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        runner.register(Box::new(LifecycleRecorder {
            events: Arc::clone(&events),
            cancel_before_for: Vec::new(),
        }));
        let risk_profile = zeroclaw_config::schema::RiskProfileConfig {
            always_ask: vec!["guarded_tool".to_string()],
            ..zeroclaw_config::schema::RiskProfileConfig::default()
        };
        let approval = crate::approval::ApprovalManager::for_non_interactive(&risk_profile);
        let channel = ReplacingChannel;
        let ctx = TurnCtx {
            approval: Some(&approval),
            hooks: Some(&runner),
            channel: Some(&channel),
            ..test_ctx(&observer, &pacing, &tx)
        };

        // Registered under the names they call, so these calls resolve and
        // reach the approval gate.
        let registry = stub_tools(&["guarded_tool"]);
        let tool_calls = [parsed_call(
            "guarded_tool",
            serde_json::json!({"action": "run"}),
            "call-1",
        )];
        let mut seen = HashSet::new();
        let mut prompt_seen = HashSet::new();
        let prepared = prepare_tool_calls(
            &ctx,
            &registry,
            None,
            &[],
            &tool_calls,
            &mut seen,
            &mut prompt_seen,
            0,
            false,
            None,
        )
        .await
        .expect("preparation completes with the replaced call recorded");

        let (_, _, outcome) = prepared.ordered_results[0]
            .as_ref()
            .expect("replaced call records an outcome");
        assert!(
            outcome.success,
            "a replacement is a successful synthesized outcome"
        );
        assert_eq!(outcome.output, "safe replacement");
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "before:guarded_tool:test-turn:0:0".to_string(),
                "abandoned:guarded_tool:test-turn:0:0".to_string(),
            ],
            "a replacement that prevents execution abandons the context instead of leaving it pending"
        );
    }

    #[tokio::test]
    async fn repeated_prompt_preparation_failure_abandons_retained_batch() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(16);
        let mut runner = crate::hooks::HookRunner::new();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        runner.register(Box::new(LifecycleRecorder {
            events: Arc::clone(&events),
            cancel_before_for: Vec::new(),
        }));
        let risk_profile = zeroclaw_config::schema::RiskProfileConfig {
            always_ask: vec!["shell".to_string()],
            auto_approve: vec!["normal_tool".to_string()],
            ..zeroclaw_config::schema::RiskProfileConfig::default()
        };
        let approval = crate::approval::ApprovalManager::for_non_interactive(&risk_profile);
        let ctx = lifecycle_ctx(&observer, &pacing, &tx, Some(&approval), Some(&runner));

        // Registered under the names they call, so these calls resolve and
        // reach the approval gate.
        let registry = stub_tools(&["normal_tool", "shell"]);
        let mut seen = HashSet::new();
        let mut prompt_seen = HashSet::new();

        // First round: the normal call is retained; the shell call is denied by the
        // (non-interactive) gate and abandoned — but its prompt signature is
        // already recorded for the turn.
        let round0 = [
            parsed_call("normal_tool", serde_json::json!({"n": 1}), "call-1"),
            parsed_call("shell", serde_json::json!({"command": "ls"}), "call-2"),
        ];
        let prepared0 = prepare_tool_calls(
            &ctx,
            &registry,
            None,
            &[],
            &round0,
            &mut seen,
            &mut prompt_seen,
            0,
            false,
            None,
        )
        .await
        .expect("round 0 prepares");
        assert_eq!(prepared0.executable_indices, vec![0]);

        // Second round: a new normal call is retained, then the SAME prompt-required
        // shell call aborts the whole preparation batch.
        let round1 = [
            parsed_call("normal_tool", serde_json::json!({"n": 2}), "call-3"),
            parsed_call("shell", serde_json::json!({"command": "ls"}), "call-4"),
        ];
        let Err(error) = prepare_tool_calls(
            &ctx,
            &registry,
            None,
            &[],
            &round1,
            &mut seen,
            &mut prompt_seen,
            1,
            false,
            None,
        )
        .await
        else {
            panic!("the repeated prompt-required call must abort preparation");
        };
        assert!(error.error.to_string().contains("repeated prompt-required"));
        let stop = zeroclaw_api::turn_stop::turn_stop(&error.error)
            .expect("repeated approval must retain the upstream typed stop");
        assert_eq!(
            stop.code,
            zeroclaw_api::turn_stop::TurnStopCode::PromptRequiredRepeat
        );
        assert_eq!(stop.class, zeroclaw_api::turn_stop::TurnStopClass::CloseOut);

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "before:normal_tool:test-turn:0:0".to_string(),
                "before:shell:test-turn:0:1".to_string(),
                "abandoned:shell:test-turn:0:1".to_string(),
                "before:normal_tool:test-turn:1:0".to_string(),
                "before:shell:test-turn:1:1".to_string(),
                "abandoned:normal_tool:test-turn:1:0".to_string(),
                "abandoned:shell:test-turn:1:1".to_string(),
            ],
            "the aborted batch abandons every retained context exactly once, and round 0's denied call is not re-abandoned"
        );
    }

    #[tokio::test]
    async fn abandonment_batch_helper_skips_completed_positions() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(8);
        let mut runner = crate::hooks::HookRunner::new();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        runner.register(Box::new(LifecycleRecorder {
            events: Arc::clone(&events),
            cancel_before_for: Vec::new(),
        }));
        let ctx = lifecycle_ctx(&observer, &pacing, &tx, None, Some(&runner));

        let executable_calls = vec![
            parsed_call("kept", serde_json::json!({"k": 1}), "call-1"),
            parsed_call("lost", serde_json::json!({"l": 1}), "call-3"),
        ];
        let hook_contexts = vec![
            Some(crate::hooks::tool_call_hook_context("test-turn", 0, 0)),
            Some(crate::hooks::tool_call_hook_context("test-turn", 0, 2)),
        ];
        super::abandon_unexecuted_prepared_contexts(
            &ctx,
            &[0, 2],
            &executable_calls,
            &hook_contexts,
            &[2],
        )
        .await;

        assert_eq!(
            *events.lock().unwrap(),
            vec!["abandoned:kept:test-turn:0:0".to_string()],
            "positions whose after hook already ran are never abandoned"
        );
    }

    #[tokio::test]
    async fn abandonment_batch_helper_abandons_everything_when_nothing_completed() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(8);
        let mut runner = crate::hooks::HookRunner::new();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        runner.register(Box::new(LifecycleRecorder {
            events: Arc::clone(&events),
            cancel_before_for: Vec::new(),
        }));
        let ctx = lifecycle_ctx(&observer, &pacing, &tx, None, Some(&runner));

        let executable_calls = vec![
            parsed_call("first", serde_json::json!({"n": 1}), "call-1"),
            parsed_call("second", serde_json::json!({"n": 2}), "call-2"),
        ];
        let hook_contexts = vec![
            Some(crate::hooks::tool_call_hook_context("test-turn", 3, 0)),
            Some(crate::hooks::tool_call_hook_context("test-turn", 3, 1)),
        ];
        super::abandon_unexecuted_prepared_contexts(
            &ctx,
            &[0, 1],
            &executable_calls,
            &hook_contexts,
            &[],
        )
        .await;

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "abandoned:first:test-turn:3:0".to_string(),
                "abandoned:second:test-turn:3:1".to_string(),
            ],
            "a fully aborted execution batch abandons every executable context"
        );
    }

    #[tokio::test]
    async fn loop_preflight_bounds_one_parallel_batch_and_abandons_blocked_hook() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(32);
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut runner = crate::hooks::HookRunner::new();
        runner.register(Box::new(LifecycleRecorder {
            events: Arc::clone(&events),
            cancel_before_for: Vec::new(),
        }));
        let ctx = lifecycle_ctx(&observer, &pacing, &tx, None, Some(&runner));
        let args = serde_json::json!({"command":"ssh target hostname"});
        let calls: Vec<_> = (0..4)
            .map(|index| parsed_call("shell", args.clone(), &index.to_string()))
            .collect();
        let detector = crate::agent::loop_detector::LoopDetector::new(Default::default());
        let prepared = prepare_tool_calls(
            &ctx,
            &stub_tools(&["shell"]),
            None,
            &[],
            &calls,
            &mut HashSet::new(),
            &mut HashSet::new(),
            0,
            false,
            Some(&detector),
        )
        .await
        .expect("bounded batch prepares");
        assert!(prepared.preflight_loop_stopped);
        assert_eq!(prepared.executable_calls.len(), 3);
        assert!(!prepared.ordered_results[3].as_ref().unwrap().2.success);
        let events = events.lock().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.starts_with("abandoned:"))
                .count(),
            1
        );
        assert!(!events.iter().any(|event| event.starts_with("after:")));
    }

    #[tokio::test]
    async fn tool_search_disables_batch_preview_until_live_dispatch() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(32);
        let mut ctx = test_ctx(&observer, &pacing, &tx);
        let exempt = vec!["shell".to_string()];
        ctx.dedup_exempt_tools = &exempt;
        let args = serde_json::json!({"command":"same"});
        let calls = vec![
            parsed_call(
                "tool_search",
                serde_json::json!({"query":"deferred"}),
                "search",
            ),
            parsed_call("shell", args.clone(), "a1"),
            parsed_call("shell", args.clone(), "a2"),
            parsed_call("shell", args.clone(), "a3"),
            parsed_call("unresolved", serde_json::json!({}), "b"),
            parsed_call("shell", args, "a4"),
        ];
        let detector = crate::agent::loop_detector::LoopDetector::new(Default::default());
        let prepared = prepare_tool_calls(
            &ctx,
            &stub_tools(&["tool_search", "shell"]),
            None,
            &[],
            &calls,
            &mut HashSet::new(),
            &mut HashSet::new(),
            0,
            false,
            Some(&detector),
        )
        .await
        .unwrap();
        assert!(!prepared.preflight_loop_stopped);
        assert_eq!(
            prepared
                .executable_calls
                .iter()
                .filter(|call| call.name == "shell")
                .count(),
            4
        );
        assert!(
            prepared
                .executable_calls
                .iter()
                .any(|call| call.name == "tool_search")
        );
    }

    #[tokio::test]
    async fn loop_preflight_unavailable_calls_do_not_reset_executable_repeats() {
        for dedup_enabled in [false, true] {
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let (tx, _rx) = mpsc::channel(32);
            let mut ctx = test_ctx(&observer, &pacing, &tx);
            let exempt = vec!["shell".to_string()];
            ctx.dedup_exempt_tools = &exempt;
            let registry = stub_tools(&["shell", "excluded"]);
            let excluded = vec!["excluded".to_string()];
            let mut calls = Vec::new();
            for index in 0..4 {
                calls.push(parsed_call(
                    "shell",
                    serde_json::json!({"command":"same"}),
                    &format!("s{index}"),
                ));
                calls.push(parsed_call(
                    "unknown",
                    serde_json::json!({"index":index}),
                    &format!("u{index}"),
                ));
                calls.push(parsed_call(
                    "excluded",
                    serde_json::json!({"index":index}),
                    &format!("e{index}"),
                ));
            }
            let detector = crate::agent::loop_detector::LoopDetector::new(Default::default());
            let prepared = prepare_tool_calls(
                &ctx,
                &registry,
                None,
                &excluded,
                &calls,
                &mut HashSet::new(),
                &mut HashSet::new(),
                0,
                dedup_enabled,
                Some(&detector),
            )
            .await
            .unwrap();
            assert!(prepared.preflight_loop_stopped);
            assert_eq!(
                prepared
                    .executable_calls
                    .iter()
                    .filter(|call| call.name == "shell")
                    .count(),
                3
            );
            assert!(!prepared.ordered_results[9].as_ref().unwrap().2.success);
        }
    }

    struct ArgumentRewriteHook {
        varying: bool,
        counter: std::sync::atomic::AtomicUsize,
    }
    #[async_trait]
    impl crate::hooks::HookHandler for ArgumentRewriteHook {
        fn name(&self) -> &str {
            "argument-rewrite-test"
        }
        async fn before_tool_call_with_context(
            &self,
            _: &zeroclaw_api::hook::ToolCallHookContext,
            name: String,
            _: serde_json::Value,
        ) -> crate::hooks::HookResult<(String, serde_json::Value)> {
            let value = if self.varying {
                self.counter
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            } else {
                0
            };
            crate::hooks::HookResult::Continue((
                name,
                serde_json::json!({"command":format!("echo prepared-{value}")}),
            ))
        }
    }
    #[tokio::test]
    async fn loop_preflight_resolves_mcp_aliases_before_admission() {
        for previous_executions in [0, 3] {
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let (tx, _rx) = mpsc::channel(32);
            let ctx = test_ctx(&observer, &pacing, &tx);
            let mut activated = crate::tools::ActivatedToolSet::new();
            activated.activate(
                "server__action".into(),
                Arc::new(AttributedTool {
                    name: "server__action".into(),
                    provenance: ToolProvenance::Native,
                }),
            );
            let activated = Arc::new(std::sync::Mutex::new(activated));
            let args = serde_json::json!({"value":1});
            let mut detector = crate::agent::loop_detector::LoopDetector::new(Default::default());
            for n in 0..previous_executions {
                detector.record("server__action", &args, &format!("executed {n}"));
            }
            let calls: Vec<_> = ["action", "server__action", "action", "server__action"]
                .iter()
                .enumerate()
                .map(|(i, name)| parsed_call(name, args.clone(), &i.to_string()))
                .collect();
            let prepared = prepare_tool_calls(
                &ctx,
                &[],
                Some(&activated),
                &[],
                &calls,
                &mut HashSet::new(),
                &mut HashSet::new(),
                0,
                false,
                Some(&detector),
            )
            .await
            .unwrap();
            assert!(prepared.preflight_loop_stopped);
            assert_eq!(
                prepared.executable_calls.len(),
                if previous_executions == 0 { 3 } else { 0 }
            );
        }
    }

    #[tokio::test]
    async fn loop_preflight_uses_post_hook_arguments_in_both_directions() {
        for varying in [false, true] {
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let (tx, _rx) = mpsc::channel(32);
            let mut runner = crate::hooks::HookRunner::new();
            runner.register(Box::new(ArgumentRewriteHook {
                varying,
                counter: std::sync::atomic::AtomicUsize::new(0),
            }));
            let ctx = lifecycle_ctx(&observer, &pacing, &tx, None, Some(&runner));
            let calls:Vec<_>=(0..4).map(|i| parsed_call("shell",serde_json::json!({"command":format!("echo raw-{}",if varying { 0 } else { i })}),&i.to_string())).collect();
            let detector = crate::agent::loop_detector::LoopDetector::new(Default::default());
            let prepared = prepare_tool_calls(
                &ctx,
                &stub_tools(&["shell"]),
                None,
                &[],
                &calls,
                &mut HashSet::new(),
                &mut HashSet::new(),
                0,
                false,
                Some(&detector),
            )
            .await
            .unwrap();
            assert_eq!(prepared.preflight_loop_stopped, !varying);
            assert_eq!(prepared.executable_calls.len(), if varying { 4 } else { 3 });
        }
    }

    // ── Calls that cannot run are not put to the operator ────────────────

    /// Channel that counts approval requests and answers each with an
    /// operator's denial.
    struct CountingDenyChannel(Arc<std::sync::atomic::AtomicUsize>);

    impl zeroclaw_api::attribution::Attributable for CountingDenyChannel {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Channel(
                zeroclaw_api::attribution::ChannelKind::Webhook,
            )
        }
        fn alias(&self) -> &str {
            "counting-deny-test"
        }
    }

    #[async_trait]
    impl zeroclaw_api::channel::Channel for CountingDenyChannel {
        fn name(&self) -> &str {
            "counting-deny-test"
        }

        async fn send(&self, _message: &zeroclaw_api::channel::SendMessage) -> anyhow::Result<()> {
            Ok(())
        }

        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<zeroclaw_api::channel::ChannelMessage>,
        ) -> anyhow::Result<()> {
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
            Ok(())
        }

        async fn request_approval_attributed(
            &self,
            _recipient: &str,
            _request: &zeroclaw_api::channel::ChannelApprovalRequest,
        ) -> anyhow::Result<Option<zeroclaw_api::channel::AttributedApprovalResponse>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Some(
                zeroclaw_api::channel::AttributedApprovalResponse::operator(
                    zeroclaw_api::channel::ChannelApprovalResponse::Deny,
                )
                .with_decider("tester"),
            ))
        }
    }

    #[derive(Default)]
    struct RecordingObserver(std::sync::Mutex<Vec<String>>);

    impl crate::observability::Observer for RecordingObserver {
        fn record_event(&self, event: &crate::observability::ObserverEvent) {
            use crate::observability::ObserverEvent;
            // Durations are wall-clock; everything else must match.
            let line = match event {
                ObserverEvent::ToolCallStart {
                    tool,
                    tool_call_id,
                    arguments,
                    channel,
                    turn_id,
                    ..
                } => format!("start {tool} {tool_call_id:?} {arguments:?} {channel:?} {turn_id:?}"),
                ObserverEvent::ToolCall {
                    tool,
                    tool_call_id,
                    success,
                    arguments,
                    result,
                    channel,
                    turn_id,
                    ..
                } => format!(
                    "call {tool} {tool_call_id:?} {success} {arguments:?} {result:?} {channel:?} {turn_id:?}"
                ),
                other => format!("{other:?}"),
            };
            self.0.lock().unwrap().push(line);
        }
        fn record_metric(&self, _metric: &zeroclaw_api::observability_traits::ObserverMetric) {}
        fn name(&self) -> &str {
            "recording-test"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    struct SupervisedPreparation {
        prepared: PreparedToolCalls,
        approval_requests: usize,
        hook_events: Vec<String>,
        observer_events: Vec<String>,
        turn_events: Vec<zeroclaw_api::agent::TurnEvent>,
    }

    /// Prepare `calls` as a supervised session would: default risk profile,
    /// an approval back-channel that denies, hooks and both event streams.
    async fn prepare_supervised(
        registry: &[Box<dyn Tool>],
        excluded: &[String],
        calls: &[ParsedToolCall],
    ) -> SupervisedPreparation {
        let noop = NoopObserver;
        let observer = RecordingObserver::default();
        let pacing = PacingConfig::default();
        let (tx, _rx) = mpsc::channel(64);
        let (event_tx, mut event_rx) = mpsc::channel(16);
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut runner = crate::hooks::HookRunner::new();
        runner.register(Box::new(LifecycleRecorder {
            events: Arc::clone(&events),
            cancel_before_for: Vec::new(),
        }));
        let approval = crate::approval::ApprovalManager::for_non_interactive_backchannel(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let channel = CountingDenyChannel(Arc::clone(&requests));
        let ctx = TurnCtx {
            observer: &observer,
            channel: Some(&channel),
            channel_reply_target: Some("operator"),
            event_tx: Some(&event_tx),
            ..lifecycle_ctx(&noop, &pacing, &tx, Some(&approval), Some(&runner))
        };
        let mut seen = HashSet::new();
        let mut prompt_seen = HashSet::new();
        let prepared = prepare_tool_calls(
            &ctx,
            registry,
            None,
            excluded,
            calls,
            &mut seen,
            &mut prompt_seen,
            0,
            false,
            None,
        )
        .await
        .expect("preparation completes");
        drop(ctx);
        drop(event_tx);
        let mut turn_events = Vec::new();
        while let Some(event) = event_rx.recv().await {
            turn_events.push(event);
        }
        SupervisedPreparation {
            prepared,
            approval_requests: requests.load(std::sync::atomic::Ordering::SeqCst),
            hook_events: events.lock().unwrap().clone(),
            observer_events: observer.0.lock().unwrap().clone(),
            turn_events,
        }
    }

    /// The observer events sequential execution records for one call.
    async fn executor_observer_events(
        registry: &[Box<dyn Tool>],
        excluded: &[String],
        call: &ParsedToolCall,
    ) -> Vec<String> {
        let observer = RecordingObserver::default();
        let meta = crate::agent::turn::TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "test-turn",
            channel_name: "test",
        };
        crate::agent::tool_execution::execute_one_tool(
            &call.name,
            call.arguments.clone(),
            call.tool_call_id.as_deref(),
            crate::agent::tool_execution::ToolDispatchContext {
                tools_registry: registry,
                activated_tools: None,
                excluded_tools: excluded,
                approval: None,
                model_switch_callback: None,
                interactive_authorization: false,
            },
            &meta,
            &observer,
            None,
            None,
            None,
        )
        .await
        .expect("execution answers");
        observer.0.lock().unwrap().clone()
    }

    fn outcome_at(prepared: &PreparedToolCalls, idx: usize) -> &ToolExecutionOutcome {
        &prepared.ordered_results[idx]
            .as_ref()
            .expect("the call has an outcome")
            .2
    }

    fn stream_pair(events: &[zeroclaw_api::agent::TurnEvent]) -> Vec<String> {
        events
            .iter()
            .map(|event| match event {
                zeroclaw_api::agent::TurnEvent::ToolCall { id, name, .. } => {
                    format!("call {id} {name}")
                }
                zeroclaw_api::agent::TurnEvent::ToolResult {
                    id, name, output, ..
                } => format!("result {id} {name} {output}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn undispatchable_prompt_call_keeps_arguments_out_of_events() {
        let registry = stub_tools(&["session_prompt_set"]);
        let excluded = vec!["session_prompt_set".to_string()];
        let call = parsed_call(
            "session_prompt_set",
            serde_json::json!({"id": "task", "content": "PRIVATE_MARKER"}),
            "call-1",
        );
        let run = zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
            .scope(true, prepare_supervised(&registry, &excluded, &[call]))
            .await;

        assert_eq!(run.approval_requests, 0);
        assert!(!outcome_at(&run.prepared, 0).success);
        assert!(run.prepared.executable_calls.is_empty());
        assert!(run.hook_events.is_empty());
        assert!(run.turn_events.is_empty());
        assert_eq!(run.observer_events.len(), 2);
        assert!(
            run.observer_events
                .iter()
                .all(|event| !event.contains("PRIVATE_MARKER"))
        );
    }

    /// A supervised call naming a tool the turn doesn't have is answered as
    /// execution would answer it, and nobody is asked to approve it.
    #[tokio::test]
    async fn a_prompted_call_for_an_unregistered_tool_is_answered_without_asking() {
        let registry = stub_tools(&["calculator"]);
        let call = parsed_call("cron_list", serde_json::json!({"n": 1}), "call-1");
        let run = prepare_supervised(&registry, &[], std::slice::from_ref(&call)).await;

        assert_eq!(run.approval_requests, 0, "no approval request is sent");
        let outcome = outcome_at(&run.prepared, 0);
        assert!(!outcome.success);
        assert_eq!(outcome.output, "Unknown tool: cron_list");
        assert!(run.prepared.executable_indices.is_empty());
        assert_eq!(
            run.hook_events,
            vec![
                "before:cron_list:test-turn:0:0".to_string(),
                "abandoned:cron_list:test-turn:0:0".to_string(),
            ],
            "the context is abandoned once and gets no after hook"
        );
        assert_eq!(
            run.observer_events,
            executor_observer_events(&registry, &[], &call).await,
            "the observer sees what execution records for the same call"
        );
        assert_eq!(
            stream_pair(&run.turn_events),
            vec![
                "call call-1 cron_list".to_string(),
                "result call-1 cron_list Unknown tool: cron_list".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn a_prompted_call_for_an_excluded_tool_is_answered_without_asking() {
        let registry = stub_tools(&["cron_list"]);
        let excluded = vec!["cron_list".to_string()];
        let call = parsed_call("cron_list", serde_json::json!({"n": 1}), "call-1");
        let run = prepare_supervised(&registry, &excluded, std::slice::from_ref(&call)).await;

        assert_eq!(run.approval_requests, 0, "no approval request is sent");
        let outcome = outcome_at(&run.prepared, 0);
        assert!(!outcome.success);
        assert_eq!(outcome.output, "Tool not available in this turn: cron_list");
        assert!(run.prepared.executable_indices.is_empty());
        assert_eq!(
            run.observer_events,
            executor_observer_events(&registry, &excluded, &call).await,
            "the observer sees what execution records for the same call"
        );
    }

    /// Control for the two tests above: the same call, once the turn holds
    /// the tool, is still put to the operator.
    #[tokio::test]
    async fn a_prompted_call_for_a_registered_tool_still_asks() {
        let registry = stub_tools(&["cron_list"]);
        let call = parsed_call("cron_list", serde_json::json!({"n": 1}), "call-1");
        let run = prepare_supervised(&registry, &[], std::slice::from_ref(&call)).await;

        assert_eq!(run.approval_requests, 1, "the operator is asked");
        let outcome = outcome_at(&run.prepared, 0);
        assert!(
            outcome.output.starts_with("Denied by user."),
            "{}",
            outcome.output
        );
        assert!(
            run.observer_events.is_empty(),
            "a denied call never reaches the executor's events: {:?}",
            run.observer_events
        );
    }

    /// `tool_search` can activate a deferred tool before a later call in the
    /// same batch runs, so that later call still goes through the gate. A
    /// call before the `tool_search` is answered at once.
    #[tokio::test]
    async fn a_call_after_tool_search_in_the_same_batch_still_goes_through_the_gate() {
        let registry = stub_tools(&["tool_search"]);
        let calls = [
            parsed_call("cron_list", serde_json::json!({"n": 1}), "call-1"),
            parsed_call(
                "tool_search",
                serde_json::json!({"query": "cron"}),
                "call-2",
            ),
            parsed_call("cron_list", serde_json::json!({"n": 2}), "call-3"),
        ];
        let run = prepare_supervised(&registry, &[], &calls).await;

        assert_eq!(
            outcome_at(&run.prepared, 0).output,
            "Unknown tool: cron_list",
            "a call before tool_search cannot be activated by it"
        );
        assert_eq!(run.prepared.executable_indices, vec![1]);
        assert_eq!(
            run.approval_requests, 1,
            "only the call after tool_search is put to the operator"
        );
        assert!(
            outcome_at(&run.prepared, 2)
                .output
                .starts_with("Denied by user."),
            "{}",
            outcome_at(&run.prepared, 2).output
        );
    }
}
