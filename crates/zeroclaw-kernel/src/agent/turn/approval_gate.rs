//! The per-tool-call approval gate: CLI prompt, channel inline approval, or
//! auto-deny, plus decision recording.

use super::context::TurnCtx;
use super::events::StreamDelta;
use super::redact::scrub_credentials;
use crate::agent::tool_execution::ToolExecutionOutcome;
use crate::approval::{ApprovalRequest, ApprovalRequirement, ApprovalResponse};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::time::Duration;

pub(crate) enum ApprovalGateOutcome {
    Proceed { approved: bool },
    Deny(ToolExecutionOutcome),
    Replace(ToolExecutionOutcome),
    Cancelled,
}

async fn persist_approval_request() -> anyhow::Result<()> {
    let Some(prepared) = zeroclaw_api::session_events::capture::current_tool_preparation() else {
        return Ok(());
    };
    prepared
        .request_approval(zeroclaw_api::session_events::capture::ApprovalRequestIntent::default())
        .await
}

fn approval_channel_response(
    decision: &ApprovalResponse,
) -> zeroclaw_api::channel::ChannelApprovalResponse {
    match decision {
        ApprovalResponse::Yes => zeroclaw_api::channel::ChannelApprovalResponse::Approve,
        ApprovalResponse::Always => zeroclaw_api::channel::ChannelApprovalResponse::AlwaysApprove,
        ApprovalResponse::No => zeroclaw_api::channel::ChannelApprovalResponse::Deny,
        ApprovalResponse::ReplaceWith(replacement) => {
            zeroclaw_api::channel::ChannelApprovalResponse::DenyWithEdit {
                replacement: replacement.clone(),
            }
        }
    }
}

fn approval_resolution_reason(
    source: zeroclaw_api::channel::ApprovalSource,
    decision: &ApprovalResponse,
) -> &'static str {
    if source.is_runtime_fail_closed() {
        return match source {
            zeroclaw_api::channel::ApprovalSource::TimedOut => "approval_timed_out",
            zeroclaw_api::channel::ApprovalSource::Unreachable => "approval_route_unreachable",
            _ => "approval_route_unavailable",
        };
    }
    match decision {
        ApprovalResponse::Yes | ApprovalResponse::Always => "operator_approved_call",
        ApprovalResponse::ReplaceWith(_) => "operator_replaced_call",
        ApprovalResponse::No => "operator_denied_call",
    }
}

async fn persist_approval_resolution(
    decision: &ApprovalResponse,
    source: zeroclaw_api::channel::ApprovalSource,
    reply_event_id: Option<zeroclaw_api::session_events::EventId>,
    decision_channel: &str,
    reason_override: Option<&str>,
) -> anyhow::Result<()> {
    let Some(prepared) = zeroclaw_api::session_events::capture::current_tool_preparation() else {
        return Ok(());
    };
    let reason = reason_override.unwrap_or_else(|| approval_resolution_reason(source, decision));
    let source_name = match source {
        zeroclaw_api::channel::ApprovalSource::Operator => "operator",
        zeroclaw_api::channel::ApprovalSource::TimedOut => "timed_out",
        zeroclaw_api::channel::ApprovalSource::Unreachable => "unreachable",
        zeroclaw_api::channel::ApprovalSource::Unavailable => "unavailable",
        _ => "runtime",
    };
    let decision_name = match decision {
        ApprovalResponse::Yes => "approve_once",
        ApprovalResponse::Always => "approve_session",
        ApprovalResponse::No => "deny",
        ApprovalResponse::ReplaceWith(_) => "replace",
    };
    prepared
        .resolve_approval(
            approval_channel_response(decision),
            reason,
            reply_event_id,
            serde_json::json!({
                "channel": decision_channel,
                "operator_reply_available": !source.is_runtime_fail_closed(),
                "source": source_name,
                "decision": decision_name,
            }),
        )
        .await
}

fn approval_persistence_failure(error: &anyhow::Error) -> ApprovalGateOutcome {
    let output =
        format!("Tool call was not executed because its approval could not be recorded: {error}");
    ::zeroclaw_log::record!(
        ERROR,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_category(::zeroclaw_log::EventCategory::Tool)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"error": format!("{error:#}")})),
        "approval request persistence failed"
    );
    ApprovalGateOutcome::Deny(ToolExecutionOutcome {
        output,
        success: false,
        error_reason: Some("approval request persistence failed".into()),
        duration: Duration::ZERO,
        receipt: None,
        output_data: None,
        attachments: Vec::new(),
    })
}

/// Run the approval flow for one tool call (upstream loop body, approval
/// section): resolve the tool's approval requirement, prompt interactively on
/// CLI or via the channel's inline approval on non-interactive channels
/// (falling back to auto-deny), and record the decision.
pub(crate) async fn gate_tool_approval(
    ctx: &TurnCtx<'_>,
    tool_name: &str,
    tool_args: &serde_json::Value,
    iteration: usize,
    position: zeroclaw_api::channel::ApprovalPosition,
) -> ApprovalGateOutcome {
    if crate::agent::tool_execution::is_sensitive_session_prompt_tool(tool_name)
        && !zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
            .try_with(|allowed| *allowed)
            .unwrap_or(false)
    {
        // A nested SOP step can retain the parent's session key without its
        // primary-turn capability. Reject after hook rewrites and before any
        // approval preview: approval cannot grant an unsupported invocation.
        // The concrete tool still rechecks its session owner at dispatch.
        return ApprovalGateOutcome::Deny(ToolExecutionOutcome {
            output: crate::i18n::get_required_cli_string("session-prompt-context-unavailable"),
            success: false,
            error_reason: Some("session prompt context unavailable".into()),
            duration: Duration::ZERO,
            receipt: None,
            output_data: None,
            attachments: Vec::new(),
        });
    }
    let session_prompt_mutation = is_session_prompt_mutation(tool_name);
    if session_prompt_mutation && ctx.session_prompt_approval_required {
        if let Err(error) = persist_approval_request().await {
            return approval_persistence_failure(&error);
        }
        return gate_session_prompt_approval(ctx, tool_name, tool_args, position).await;
    }

    let mut approval_requirement = ctx
        .approval
        .map(|mgr| mgr.approval_requirement(tool_name))
        .unwrap_or(ApprovalRequirement::NotRequired);
    if let Some(mgr) = ctx.approval
        && approval_requirement == ApprovalRequirement::Prompt
    {
        if let Err(error) = persist_approval_request().await {
            return approval_persistence_failure(&error);
        }
        // The relaxed session-prompt policy skips only the dedicated exact
        // confirmation. Ordinary approval and audit surfaces remain exports,
        // so they receive stable metadata rather than attachment content.
        let approval_args = generic_approval_arguments(tool_name, tool_args);
        let request = ApprovalRequest {
            tool_name: tool_name.to_string(),
            arguments: approval_args.clone(),
        };

        // Interactive CLI: prompt the operator.
        // Non-interactive (channels): try the channel's inline
        // approval (e.g. Telegram inline keyboard) before falling
        // back to auto-deny.
        let (decision, decided_by, unanswerable, source, reply_event_id) = if mgr
            .is_non_interactive()
        {
            let attributed = if let Some(ch) = ctx.channel {
                let arguments_summary = mgr.preview_args(&request.arguments);
                let arguments_summary =
                    match (ctx.channel_name, ctx.agent_alias, ctx.parent_agent_alias) {
                        ("delegate", Some(target), Some(caller)) => {
                            let attribution = crate::i18n::get_required_cli_string_with_args(
                                "channel-approval-independent-delegate",
                                &[
                                    ("target", &format!("{target:?}")),
                                    ("caller", &format!("{caller:?}")),
                                ],
                            );
                            format!("{attribution}\n{arguments_summary}")
                        }
                        _ => arguments_summary,
                    };
                let ch_request = zeroclaw_api::channel::ChannelApprovalRequest {
                    tool_name: request.tool_name.clone(),
                    arguments_summary,
                    raw_arguments: Some(request.arguments.clone()),
                    position: Some(position),
                    thread_ts: ctx.channel_thread_ts.map(str::to_owned),
                    strict_session_prompt_approval: false,
                };
                let recipient = ctx.channel_reply_target.unwrap_or_default();
                // Narration rides the async delta queue to the draft updater,
                // while this approval call goes to the channel directly and
                // can overtake it. A flush barrier waits until the updater
                // consumed (and flushed) the turn's narration, so the user
                // sees the pre-tool message before the approval prompt.
                if ch.supports_turn_flush_narration()
                    && let Some(tx) = ctx.on_delta
                {
                    let (barrier, ack) = StreamDelta::flush_barrier();
                    if tx.send(barrier).await.is_ok() {
                        let _ = ack.await;
                    }
                }
                let response = if let Some(cancel) = ctx.cancellation_token {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => return ApprovalGateOutcome::Cancelled,
                        response = ch.request_approval_attributed(recipient, &ch_request) => response,
                    }
                } else {
                    ch.request_approval_attributed(recipient, &ch_request).await
                };
                match response {
                    Ok(Some(a)) => Some(a),
                    Ok(None) if mgr.unsupported_backchannel_may_fall_back(tool_name) => {
                        if let Err(error) = persist_approval_resolution(
                            &ApprovalResponse::No,
                            zeroclaw_api::channel::ApprovalSource::Unavailable,
                            None,
                            ctx.channel_name,
                            Some("approval_channel_unsupported"),
                        )
                        .await
                        {
                            return approval_persistence_failure(&error);
                        }
                        return ApprovalGateOutcome::Proceed { approved: false };
                    }
                    Ok(None) => None,
                    Err(e) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Fail
                            )
                            .with_category(::zeroclaw_log::EventCategory::Tool)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                            "Channel approval request failed"
                        );
                        None
                    }
                }
            } else {
                None
            };
            // The deciding back-channel (when a fan-out bridge answered) rides
            // back on the response itself, so attribution can't be cross-wired
            // by a concurrent approval on the same channel instance.
            let decided_by = attributed.as_ref().and_then(|a| a.decided_by.clone());
            let source = attributed
                .as_ref()
                .map(|a| a.source)
                .unwrap_or(zeroclaw_api::channel::ApprovalSource::Unavailable);
            let reply_event_id = attributed.as_ref().and_then(|a| a.reply_event_id.clone());
            // Whether an operator actually decided, taken from the response's own
            // provenance rather than inferred.
            //
            // `attributed.is_none()` is NOT sufficient: a fail-closed approval route
            // returns `Some(Deny)` with no decider when the approver is missing,
            // unreachable, silent, or timed out, and a direct channel timeout does the
            // same. Those are runtime denials wearing an operator's clothes. Nor does
            // `decided_by.is_none()` work, since a single non-fan-out channel leaves
            // that `None` for a real human answer.
            let unanswerable = attributed
                .as_ref()
                .map(|a| a.source.is_runtime_fail_closed())
                .unwrap_or(true);
            let decision = match attributed.map(|a| a.response) {
                Some(zeroclaw_api::channel::ChannelApprovalResponse::Approve) => {
                    ApprovalResponse::Yes
                }
                Some(zeroclaw_api::channel::ChannelApprovalResponse::AlwaysApprove) => {
                    ApprovalResponse::Always
                }
                Some(zeroclaw_api::channel::ChannelApprovalResponse::Deny) => ApprovalResponse::No,
                Some(zeroclaw_api::channel::ChannelApprovalResponse::DenyWithEdit {
                    replacement,
                }) => ApprovalResponse::ReplaceWith(replacement),
                // Channel doesn't support approval — auto-deny.
                None => ApprovalResponse::No,
            };
            (decision, decided_by, unanswerable, source, reply_event_id)
        } else {
            match mgr.prompt_cli(&request) {
                Ok(decision) => (
                    decision,
                    None,
                    false,
                    zeroclaw_api::channel::ApprovalSource::Operator,
                    None,
                ),
                Err(_) => (
                    ApprovalResponse::No,
                    None,
                    true,
                    zeroclaw_api::channel::ApprovalSource::Unreachable,
                    None,
                ),
            }
        };

        let decision_channel = decided_by.unwrap_or_else(|| ctx.channel_name.to_string());
        // A replacement is provider-visible working context, but the approval
        // audit is an export. Preserve the decision kind without retaining a
        // replacement body for a session-prompt mutation.
        let audit_decision = if session_prompt_mutation {
            match decision {
                ApprovalResponse::ReplaceWith(_) => ApprovalResponse::ReplaceWith(
                    "[Session-prompt replacement omitted from export]".to_string(),
                ),
                _ => decision.clone(),
            }
        } else {
            decision.clone()
        };
        mgr.record_decision(
            tool_name,
            &approval_args,
            &audit_decision,
            &decision_channel,
        );
        if let Err(error) =
            persist_approval_resolution(&decision, source, reply_event_id, &decision_channel, None)
                .await
        {
            return approval_persistence_failure(&error);
        }

        if decision == ApprovalResponse::No {
            // This string is fed back to the MODEL, so it states the outcome and
            // stops there. It deliberately does not name the settings that would
            // permit the call: `auto_approve` bypasses operator approval for that
            // tool and `level = "full"` auto-approves uncovered tools (tools in
            // `always_ask` still prompt or fail closed). Putting that remedy in
            // front of the model invites it to argue for expanding its own
            // privileges, which is a disproportionate response to an approval
            // channel being unavailable.
            // Operators get the actionable advice through the WARN record below and
            // the UI, where changing policy is actually their decision to make.
            let denied = if unanswerable {
                format!(
                    "Tool call not executed: '{tool_name}' requires approval and no operator \
                     decision was available, so the runtime denied it by policy. This was not \
                     a user's decision."
                )
            } else {
                // A real operator said no. The three-word form this replaces
                // carried the fact and none of its meaning, so the model
                // supplied the meaning itself and did not do it the same way
                // twice: on one run it reported the decline correctly, on the
                // next it offered three invented causes, none of them what
                // happened. The host owns the fact, so the host states what it
                // means. `Denied by user.` is kept as the opening sentence
                // because it is the phrase that distinguishes this path from
                // the runtime-generated denial above, and dropping it would
                // lose that distinction for every reader that already looks
                // for it.
                format!(
                    "Denied by user. The operator was asked to approve \
                     '{tool_name}' and declined, so the call did not run. Tell \
                     the user the request was declined. Do not retry this call \
                     and do not speculate about why it was declined."
                )
            };
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_category(::zeroclaw_log::EventCategory::Tool)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "model": ctx.model,
                        "iteration": iteration + 1,
                        "tool": tool_name,
                        "arguments": scrub_credentials(&approval_args.to_string()),
                        "result": denied,
                        "trace_id": ctx.turn_id,
                        // Operator-facing only. The remedy lives here rather than
                        // in `result`, which is shown to the model: deciding to
                        // relax an approval policy is the operator's call, and
                        // putting the option in front of the model would invite it
                        // to lobby for its own privilege expansion.
                        "denied_by_runtime": unanswerable,
                        "operator_hint": if unanswerable {
                            if mgr.is_non_interactive() {
                                Some("No operator could be asked. Check that an approval-capable \
                                      channel is connected and that the agent's approval route names \
                                      a registered, reachable approver. If this tool should run \
                                      unattended, review the agent's risk profile deliberately.")
                            } else {
                                Some("CLI approval input was unavailable. Run with a controlling \
                                      terminal or readable stdin so an operator can answer. If this \
                                      tool should run unattended, review the agent's risk profile \
                                      deliberately.")
                            }
                        } else {
                            None
                        },
                    })),
                "tool_call_result"
            );
            if let Some(tx) = ctx.on_delta {
                let _ = tx
                    .send(StreamDelta::Status(format!(
                        "\u{274c} {}: {}\n",
                        tool_name, denied
                    )))
                    .await;
            }
            return ApprovalGateOutcome::Deny(ToolExecutionOutcome {
                output: denied.clone(),
                attachments: Vec::new(),
                success: false,
                error_reason: Some(denied),
                duration: Duration::ZERO,
                receipt: None,
                output_data: None,
            });
        }

        if let ApprovalResponse::ReplaceWith(replacement) = &decision {
            if let Some(tx) = ctx.on_delta {
                let _ = tx
                    .send(StreamDelta::Status(format!(
                        "\u{270f} {}: replaced by user\n",
                        tool_name
                    )))
                    .await;
            }
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Approve)
                    .with_category(::zeroclaw_log::EventCategory::Tool)
                    .with_outcome(::zeroclaw_log::EventOutcome::Success)
                    .with_attrs(::serde_json::json!({
                        "model": ctx.model,
                        "iteration": iteration + 1,
                        "tool": tool_name,
                        "arguments": scrub_credentials(&approval_args.to_string()),
                        "replaced": true,
                        "output": if session_prompt_mutation {
                            "[Session-prompt replacement omitted from export]".to_string()
                        } else {
                            scrub_credentials(replacement)
                        },
                        "trace_id": ctx.turn_id,
                    })),
                "tool_call_result"
            );
            return ApprovalGateOutcome::Replace(ToolExecutionOutcome {
                output: crate::approval::sanitize_tool_replacement(replacement),
                attachments: Vec::new(),
                success: true,
                error_reason: None,
                duration: Duration::ZERO,
                receipt: None,
                output_data: None,
            });
        }

        if matches!(decision, ApprovalResponse::Yes | ApprovalResponse::Always) {
            approval_requirement = ApprovalRequirement::Approved;
        }
    }

    ApprovalGateOutcome::Proceed {
        approved: approval_requirement == ApprovalRequirement::Approved,
    }
}

fn is_session_prompt_mutation(tool_name: &str) -> bool {
    zeroclaw_api::SESSION_PROMPT_MUTATION_TOOL_NAMES.contains(&tool_name)
}

/// Render arguments for ordinary approval and audit exports. The set tool's
/// body is model-visible only through the provider context, explicit list
/// result, and exact one-time confirmation; a relaxed confirmation policy does
/// not make the body safe for generic approval sinks.
fn generic_approval_arguments(tool_name: &str, tool_args: &serde_json::Value) -> serde_json::Value {
    if !is_session_prompt_mutation(tool_name) {
        return tool_args.clone();
    }

    let raw_id = tool_args
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let attachment_id = zeroclaw_infra::session_prompts::validate_prompt_id(raw_id).ok();
    let action = if tool_name == "session_prompt_set" {
        "set"
    } else {
        "delete"
    };
    let content_sha256 = if action == "set" {
        tool_args
            .get("content")
            .and_then(serde_json::Value::as_str)
            // Validate before hashing so an impossible mutation is never
            // rendered or digested for an approval request.
            .and_then(|content| {
                zeroclaw_infra::session_prompts::validate_prompt(raw_id, content)
                    .ok()
                    .map(|_| format!("{:x}", Sha256::digest(content.as_bytes())))
            })
    } else {
        None
    };

    serde_json::json!({
        "storage_domain": "sqlite chat session prompts",
        "action": action,
        "attachment_id": attachment_id,
        "content_sha256": content_sha256,
    })
}

fn session_prompt_approval_summary(
    tool_name: &str,
    tool_args: &serde_json::Value,
) -> Result<String, &'static str> {
    let session_id = zeroclaw_api::TOOL_LOOP_SESSION_ID
        .try_with(Clone::clone)
        .ok()
        .flatten()
        .ok_or("no active chat session is available for confirmation")?;
    let raw_id = tool_args
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or("the attachment id is missing")?;
    // Storage accepts only this canonical representation. Validate before the
    // operator sees the binding so approval and execution cannot disagree.
    let id = zeroclaw_infra::session_prompts::validate_prompt_id(raw_id)
        .map_err(|_| "the attachment id is invalid")?;
    let action = if tool_name == "session_prompt_set" {
        "set"
    } else {
        "delete"
    };
    let mut summary = crate::i18n::get_required_cli_string("session-prompt-approval-description");
    summary.push('\n');
    // These labels and action tokens are stable technical binding keys across
    // locales, not translatable prose. Localize only the domain description;
    // exact IDs, digests and proposed content must remain unchanged. The
    // structured approval identity is independent of this display description.
    let _ = writeln!(summary, "action: {action}");
    let domain = crate::i18n::get_required_cli_string("session-prompt-approval-domain");
    let _ = writeln!(summary, "storage_domain: {domain}");
    let _ = writeln!(
        summary,
        "session_id: {}",
        escape_prompt_preview(&session_id)
    );
    let _ = writeln!(summary, "attachment_id: {id}");
    if action == "set" {
        let content = tool_args
            .get("content")
            .and_then(serde_json::Value::as_str)
            .ok_or("the prompt content is missing")?;
        // Keep approval work below the same content bound as persistence. This
        // avoids hashing or rendering an oversized request that cannot run.
        zeroclaw_infra::session_prompts::validate_prompt(&id, content)
            .map_err(|_| "the prompt content is invalid")?;
        let digest = Sha256::digest(content.as_bytes());
        let _ = writeln!(summary, "content_sha256: {digest:x}");
        let _ = writeln!(
            summary,
            "content_escaped: {}",
            escape_prompt_preview(content)
        );
    }
    Ok(summary)
}

/// Render untrusted prompt text for an approval surface without allowing
/// terminal controls or invisible format characters to conceal its content.
/// This is a display encoding only; storage, hashing and injection use the
/// original text, including joiners and variation selectors.
fn escape_prompt_preview(content: &str) -> String {
    let mut escaped = String::with_capacity(content.len() + 2);
    escaped.push('"');
    for ch in content.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            ch if ch.is_control() || is_invisible_prompt_character(ch) => {
                let _ = write!(escaped, "\\u{{{:04X}}}", ch as u32);
            }
            ch => escaped.push(ch),
        }
    }
    escaped.push('"');
    escaped
}

/// Union of Unicode 17 Default_Ignorable_Code_Point and General_Category=Cf.
/// Keep reserved default-ignorables too: a renderer cannot make them reliably
/// inspectable. The exhaustive property regression detects table drift.
/// Sources: <https://www.unicode.org/Public/17.0.0/ucd/DerivedCoreProperties.txt>
/// and <https://www.unicode.org/Public/17.0.0/ucd/extracted/DerivedGeneralCategory.txt>.
fn is_invisible_prompt_character(ch: char) -> bool {
    matches!(
        ch,
        '\u{00ad}'
            | '\u{034f}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061c}'
            | '\u{06dd}'
            | '\u{070f}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08e2}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

async fn gate_session_prompt_approval(
    ctx: &TurnCtx<'_>,
    tool_name: &str,
    tool_args: &serde_json::Value,
    position: zeroclaw_api::channel::ApprovalPosition,
) -> ApprovalGateOutcome {
    let denied = |reason: &str| {
        ApprovalGateOutcome::Deny(ToolExecutionOutcome {
            output: crate::i18n::get_required_cli_string_with_args(
                "session-prompt-approval-denied",
                &[("reason", reason)],
            ),
            success: false,
            error_reason: Some("session prompt mutation denied".to_string()),
            duration: Duration::ZERO,
            receipt: None,
            output_data: None,
            attachments: Vec::new(),
        })
    };
    let Ok(summary) = session_prompt_approval_summary(tool_name, tool_args) else {
        return denied(&crate::i18n::get_required_cli_string(
            "session-prompt-approval-binding-failed",
        ));
    };
    let Some(mgr) = ctx.approval else {
        return denied(&crate::i18n::get_required_cli_string(
            "session-prompt-approval-manager-unavailable",
        ));
    };

    let (
        approved,
        decision_channel,
        denial_reason_key,
        runtime_denial,
        resolution_response,
        resolution_source,
        reply_event_id,
    ) = if mgr.is_non_interactive() {
        let Some(channel) = ctx.channel else {
            return denied(&crate::i18n::get_required_cli_string(
                "session-prompt-approval-channel-unavailable",
            ));
        };
        let request = zeroclaw_api::channel::ChannelApprovalRequest {
            tool_name: tool_name.to_string(),
            arguments_summary: summary,
            // Prompt content belongs only on the approval surface, never in the
            // generic structured arguments that downstream event consumers log.
            raw_arguments: None,
            position: Some(position),
            thread_ts: ctx.channel_thread_ts.map(str::to_owned),
            strict_session_prompt_approval: true,
        };
        let response = if let Some(cancel) = ctx.cancellation_token {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return ApprovalGateOutcome::Cancelled,
                response = channel.request_approval_attributed(ctx.channel_reply_target.unwrap_or_default(), &request) => response,
            }
        } else {
            channel
                .request_approval_attributed(ctx.channel_reply_target.unwrap_or_default(), &request)
                .await
        };
        match response {
            Ok(Some(attributed)) => {
                let source = attributed.source;
                let reply_event_id = attributed.reply_event_id.clone();
                let response = attributed.response;
                (
                    !source.is_runtime_fail_closed()
                        && matches!(
                            &response,
                            zeroclaw_api::channel::ChannelApprovalResponse::Approve
                        ),
                    ctx.channel_name,
                    None,
                    source.is_runtime_fail_closed(),
                    response,
                    source,
                    reply_event_id,
                )
            }
            Ok(None) => (
                false,
                ctx.channel_name,
                Some("session-prompt-approval-unavailable"),
                false,
                zeroclaw_api::channel::ChannelApprovalResponse::Deny,
                zeroclaw_api::channel::ApprovalSource::Unavailable,
                None,
            ),
            Err(_) => (
                false,
                ctx.channel_name,
                Some("session-prompt-approval-delivery-failed"),
                false,
                zeroclaw_api::channel::ChannelApprovalResponse::Deny,
                zeroclaw_api::channel::ApprovalSource::Unreachable,
                None,
            ),
        }
    } else {
        let approved = mgr.prompt_cli_once(
            &crate::i18n::get_required_cli_string("session-prompt-approval-heading"),
            &summary,
        );
        (
            approved,
            ctx.channel_name,
            None,
            false,
            if approved {
                zeroclaw_api::channel::ChannelApprovalResponse::Approve
            } else {
                zeroclaw_api::channel::ChannelApprovalResponse::Deny
            },
            zeroclaw_api::channel::ApprovalSource::Operator,
            None,
        )
    };

    let audit_args = generic_approval_arguments(tool_name, tool_args);
    mgr.record_decision(
        tool_name,
        &audit_args,
        &if approved {
            crate::approval::ApprovalResponse::Yes
        } else {
            crate::approval::ApprovalResponse::No
        },
        decision_channel,
    );
    let resolution = match resolution_response {
        zeroclaw_api::channel::ChannelApprovalResponse::Approve => ApprovalResponse::Yes,
        zeroclaw_api::channel::ChannelApprovalResponse::AlwaysApprove => ApprovalResponse::Always,
        zeroclaw_api::channel::ChannelApprovalResponse::Deny => ApprovalResponse::No,
        zeroclaw_api::channel::ChannelApprovalResponse::DenyWithEdit { replacement } => {
            ApprovalResponse::ReplaceWith(replacement)
        }
    };
    if let Err(error) = persist_approval_resolution(
        &resolution,
        resolution_source,
        reply_event_id,
        decision_channel,
        None,
    )
    .await
    {
        return approval_persistence_failure(&error);
    }

    if approved {
        ApprovalGateOutcome::Proceed { approved: true }
    } else if runtime_denial {
        // A timeout may follow successful delivery; report the absent decision,
        // not an invented operator refusal or a claim that nobody was asked.
        denied(&crate::i18n::get_required_cli_string(
            "session-prompt-approval-runtime-denial",
        ))
    } else if let Some(key) = denial_reason_key {
        // Keep runtime delivery failures distinct from an operator refusal,
        // while recording the same content-free denial audit above.
        denied(&crate::i18n::get_required_cli_string(key))
    } else {
        denied(&crate::i18n::get_required_cli_string(
            "session-prompt-approval-not-granted",
        ))
    }
}

#[cfg(test)]
fn is_one_time_session_prompt_approval(
    approval: &zeroclaw_api::channel::AttributedApprovalResponse,
) -> bool {
    !approval.source.is_runtime_fail_closed()
        && matches!(
            approval.response,
            zeroclaw_api::channel::ChannelApprovalResponse::Approve
        )
}

#[cfg(test)]
mod tests {
    use super::{
        ApprovalGateOutcome, escape_prompt_preview, gate_tool_approval, generic_approval_arguments,
        is_invisible_prompt_character, is_one_time_session_prompt_approval,
        is_session_prompt_mutation, session_prompt_approval_summary,
    };
    use crate::agent::turn::context::TurnCtx;
    use crate::approval::ApprovalManager;
    use crate::observability::NoopObserver;
    use crate::security::AutonomyLevel;
    use async_trait::async_trait;
    use parking_lot::Mutex;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use zeroclaw_api::attribution::{Attributable, ChannelKind, Role};
    use zeroclaw_api::channel::{
        ApprovalSource, AttributedApprovalResponse, Channel, ChannelApprovalRequest,
        ChannelApprovalResponse, ChannelMessage, SendMessage,
    };
    use zeroclaw_config::schema::{PacingConfig, RiskProfileConfig, StreamReasoningMode};

    struct CapturingApprovalChannel {
        response: Option<ChannelApprovalResponse>,
        source: ApprovalSource,
        delivery_error: bool,
        requests: Mutex<Vec<ChannelApprovalRequest>>,
    }

    fn full_always_ask_profile() -> RiskProfileConfig {
        RiskProfileConfig {
            level: AutonomyLevel::Full,
            always_ask: vec![" shell ".into()],
            ..RiskProfileConfig::default()
        }
    }

    fn test_ctx<'a>(
        observer: &'a NoopObserver,
        pacing: &'a PacingConfig,
        approval: Option<&'a ApprovalManager>,
        channel: Option<&'a dyn Channel>,
    ) -> TurnCtx<'a> {
        TurnCtx {
            parent_agent_alias: None,
            observer,
            provider_name: "stub",
            model: "stub-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
            temperature: None,
            approval,
            session_prompt_approval_required: true,
            channel_name: "test",
            channel_reply_target: Some("operator"),
            cancellation_token: None,
            on_delta: None,
            event_tx: None,
            hooks: None,
            dedup_exempt_tools: &[],
            pacing,
            strict_tool_parsing: false,
            channel,
            agent_alias: None,
            draft_reasoning: zeroclaw_config::schema::StreamReasoningMode::Status,
            turn_id: "trace-approval-gate",
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        }
    }

    // Re-execute this test in a new session so /dev/tty is genuinely unavailable.
    // Only the child owns stdin and the process-global log subscriber.
    #[cfg(unix)]
    #[tokio::test]
    async fn cli_approval_input_provenance_regression_11335() {
        use std::io::Write;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        const CHILD_MODE: &str = "ZEROCLAW_TEST_11335_APPROVAL_CHILD";
        const TEST_NAME: &str =
            "agent::turn::approval_gate::tests::cli_approval_input_provenance_regression_11335";

        let Ok(mode) = std::env::var(CHILD_MODE) else {
            let mut failures = Vec::new();
            for (mode, input) in [
                ("no", Some("n\n")),
                ("blank", Some("\n")),
                ("unknown", Some("maybe\n")),
                ("yes", Some("y\n")),
                ("always", Some("always\n")),
                ("eof", None),
                ("read_error", None),
            ] {
                let mut command = Command::new(std::env::current_exe().unwrap());
                command
                    .args(["--exact", TEST_NAME, "--nocapture", "--test-threads=1"])
                    .env(CHILD_MODE, mode)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                // SAFETY: setsid is async-signal-safe; no Rust locks or allocations
                // are used in the post-fork hook before exec.
                unsafe {
                    command.pre_exec(|| {
                        if libc::setsid() == -1 {
                            Err(std::io::Error::last_os_error())
                        } else {
                            Ok(())
                        }
                    });
                }
                if mode == "read_error" {
                    // Reading a directory as stdin produces a real I/O error.
                    command.stdin(Stdio::from(std::fs::File::open("/").unwrap()));
                } else if input.is_some() {
                    command.stdin(Stdio::piped());
                } else {
                    command.stdin(Stdio::null());
                }
                let mut child = command.spawn().unwrap();
                if let Some(input) = input {
                    child
                        .stdin
                        .take()
                        .unwrap()
                        .write_all(input.as_bytes())
                        .unwrap();
                }
                let output = child.wait_with_output().unwrap();
                if !output.status.success() {
                    failures.push(format!(
                        "{mode}: {}\n{}\n{}",
                        output.status,
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    ));
                } else {
                    print!("{}", String::from_utf8_lossy(&output.stdout));
                    println!("CLI approval control {mode}: passed");
                }
            }
            assert!(failures.is_empty(), "{}", failures.join("\n"));
            return;
        };

        assert!(std::fs::File::open("/dev/tty").is_err());
        zeroclaw_log::try_install_capture_subscriber();
        let mut log_events = zeroclaw_log::subscribe_or_install();
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let profile = RiskProfileConfig {
            level: AutonomyLevel::Supervised,
            auto_approve: Vec::new(),
            always_ask: Vec::new(),
            ..RiskProfileConfig::default()
        };
        let approval = ApprovalManager::from_risk_profile(&profile);
        assert!(approval.needs_approval("shell"));
        let ctx = TurnCtx {
            session_prompt_approval_required: false,
            channel_name: "cli",
            ..test_ctx(&observer, &pacing, Some(&approval), None)
        };
        let outcome = gate_tool_approval(
            &ctx,
            "shell",
            &serde_json::json!({"command": "true"}),
            0,
            zeroclaw_api::channel::ApprovalPosition { index: 1, total: 1 },
        )
        .await;
        let unavailable = mode == "eof" || mode == "read_error";
        if mode == "yes" || mode == "always" {
            assert!(matches!(
                outcome,
                ApprovalGateOutcome::Proceed { approved: true }
            ));
        } else {
            let ApprovalGateOutcome::Deny(outcome) = outcome else {
                panic!("{mode} must remain fail-closed");
            };
            assert!(!outcome.success);
            if unavailable {
                assert!(
                    outcome
                        .output
                        .contains("no operator decision was available"),
                    "{mode} was incorrectly attributed: {}",
                    outcome.output
                );
                assert!(outcome.output.contains("This was not a user's decision."));
                assert!(!outcome.output.contains("Denied by user"));
            } else {
                assert!(outcome.output.starts_with("Denied by user."));
            }
            let mut rejection = None;
            while let Ok(event) = log_events.try_recv() {
                if event["attributes"]["tool"] == "shell"
                    && event["attributes"].get("denied_by_runtime").is_some()
                {
                    rejection = Some(event);
                }
            }
            let rejection = rejection.expect("real approval rejection audit event");
            assert_eq!(rejection["attributes"]["denied_by_runtime"], unavailable);
            assert_eq!(
                rejection["attributes"]["operator_hint"].is_string(),
                unavailable
            );
            assert_eq!(rejection["attributes"]["result"], outcome.output);
            println!("CLI approval observed {mode}: {}", rejection["attributes"]);
        }
        let expected_decision = match mode.as_str() {
            "yes" => crate::approval::ApprovalResponse::Yes,
            "always" => crate::approval::ApprovalResponse::Always,
            _ => crate::approval::ApprovalResponse::No,
        };
        let decisions = approval.audit_log();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].decision, expected_decision);
        assert_eq!(
            approval.session_allowlist().contains("shell"),
            mode == "always"
        );
    }

    struct ApprovingChannel {
        approval_requests: Arc<AtomicUsize>,
        threads: Arc<std::sync::Mutex<Vec<Option<String>>>>,
    }

    impl Attributable for ApprovingChannel {
        fn role(&self) -> Role {
            Role::Channel(ChannelKind::AcpChannel)
        }
        fn alias(&self) -> &str {
            "approving-test"
        }
    }

    #[async_trait]
    impl Channel for ApprovingChannel {
        fn name(&self) -> &str {
            "approving-test"
        }

        async fn send(&self, _message: &SendMessage) -> anyhow::Result<()> {
            Ok(())
        }

        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn request_approval_attributed(
            &self,
            _recipient: &str,
            request: &ChannelApprovalRequest,
        ) -> anyhow::Result<Option<AttributedApprovalResponse>> {
            self.approval_requests.fetch_add(1, Ordering::SeqCst);
            self.threads.lock().unwrap().push(request.thread_ts.clone());
            Ok(Some(AttributedApprovalResponse::operator(
                ChannelApprovalResponse::Approve,
            )))
        }
    }

    #[tokio::test]
    async fn full_always_ask_fail_closed_without_channel_does_not_execute() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let profile = full_always_ask_profile();
        let approval = ApprovalManager::for_non_interactive(&profile);
        let ctx = test_ctx(&observer, &pacing, Some(&approval), None);

        match gate_tool_approval(
            &ctx,
            "shell",
            &serde_json::json!({"command": "ls"}),
            0,
            zeroclaw_api::channel::ApprovalPosition { index: 1, total: 1 },
        )
        .await
        {
            ApprovalGateOutcome::Deny(outcome) => {
                assert!(!outcome.success);
                assert!(
                    outcome.output.contains("requires approval"),
                    "plain non-interactive Full+always_ask must fail closed, got {}",
                    outcome.output
                );
            }
            ApprovalGateOutcome::Proceed { approved } => {
                panic!("listed Full tool must not silently execute (approved={approved})")
            }
            ApprovalGateOutcome::Replace(_) => panic!("listed Full tool must not be replaced"),
            ApprovalGateOutcome::Cancelled => panic!("unexpected cancellation"),
        }

        match gate_tool_approval(
            &ctx,
            "file_write",
            &serde_json::json!({"path": "x"}),
            0,
            zeroclaw_api::channel::ApprovalPosition { index: 1, total: 1 },
        )
        .await
        {
            ApprovalGateOutcome::Proceed { approved: true } => {}
            ApprovalGateOutcome::Proceed { approved: false } => {
                panic!("uncovered Full tool must still auto-approve")
            }
            ApprovalGateOutcome::Deny(_)
            | ApprovalGateOutcome::Replace(_)
            | ApprovalGateOutcome::Cancelled => {
                panic!("uncovered Full tool must still auto-approve")
            }
        }
    }

    #[tokio::test]
    async fn full_always_ask_backchannel_requests_approval_and_uncovered_still_executes() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let profile = full_always_ask_profile();
        let approval = ApprovalManager::for_non_interactive_backchannel(&profile);
        let requests = Arc::new(AtomicUsize::new(0));
        let channel = ApprovingChannel {
            approval_requests: Arc::clone(&requests),
            threads: Arc::default(),
        };
        let ctx = test_ctx(&observer, &pacing, Some(&approval), Some(&channel));

        match gate_tool_approval(
            &ctx,
            "shell",
            &serde_json::json!({"command": "ls"}),
            0,
            zeroclaw_api::channel::ApprovalPosition { index: 1, total: 1 },
        )
        .await
        {
            ApprovalGateOutcome::Proceed { approved: true } => {}
            ApprovalGateOutcome::Proceed { approved: false } => {
                panic!("back-channel approval must mark the listed tool approved")
            }
            ApprovalGateOutcome::Deny(outcome) => {
                panic!(
                    "back-channel approval must permit the listed tool, got {}",
                    outcome.output
                )
            }
            ApprovalGateOutcome::Replace(_) => panic!("unexpected replace"),
            ApprovalGateOutcome::Cancelled => panic!("unexpected cancellation"),
        }
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "listed Full tool must go through the real back-channel request path"
        );

        match gate_tool_approval(
            &ctx,
            "file_write",
            &serde_json::json!({"path": "x"}),
            0,
            zeroclaw_api::channel::ApprovalPosition { index: 1, total: 1 },
        )
        .await
        {
            ApprovalGateOutcome::Proceed { approved: true } => {}
            ApprovalGateOutcome::Proceed { approved: false }
            | ApprovalGateOutcome::Deny(_)
            | ApprovalGateOutcome::Replace(_)
            | ApprovalGateOutcome::Cancelled => {
                panic!("uncovered Full tool must still auto-approve")
            }
        }
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "uncovered Full tool must not prompt the back-channel"
        );
    }

    #[tokio::test]
    async fn channel_approval_request_carries_the_turn_thread() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let profile = full_always_ask_profile();
        let approval = ApprovalManager::for_non_interactive_backchannel(&profile);
        let threads = Arc::new(std::sync::Mutex::new(Vec::new()));
        let channel = ApprovingChannel {
            approval_requests: Arc::new(AtomicUsize::new(0)),
            threads: Arc::clone(&threads),
        };
        for thread in [Some("$root:server"), None] {
            let ctx = TurnCtx {
                session_prompt_approval_required: false,
                channel_thread_ts: thread,
                ..test_ctx(&observer, &pacing, Some(&approval), Some(&channel))
            };
            let outcome = gate_tool_approval(
                &ctx,
                "shell",
                &serde_json::json!({"command": "ls"}),
                0,
                zeroclaw_api::channel::ApprovalPosition { index: 1, total: 1 },
            )
            .await;
            assert!(matches!(
                outcome,
                ApprovalGateOutcome::Proceed { approved: true }
            ));
        }
        assert_eq!(
            *threads.lock().unwrap(),
            vec![Some("$root:server".to_string()), None]
        );
    }

    #[tokio::test]
    async fn cancelling_turn_drops_pending_channel_approval() {
        struct PendingApprovalChannel {
            notified: mpsc::Sender<()>,
            pending: Arc<AtomicBool>,
        }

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
                struct PendingGuard(Arc<AtomicBool>);
                impl Drop for PendingGuard {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::SeqCst);
                    }
                }
                self.pending.store(true, Ordering::SeqCst);
                let _guard = PendingGuard(Arc::clone(&self.pending));
                let _ = self.notified.send(()).await;
                std::future::pending::<anyhow::Result<Option<ChannelApprovalResponse>>>().await
            }
        }

        let (writer_tx, mut writer_rx) = mpsc::channel::<()>(4);
        let pending = Arc::new(AtomicBool::new(false));
        let channel = PendingApprovalChannel {
            notified: writer_tx,
            pending: Arc::clone(&pending),
        };
        let approval =
            ApprovalManager::for_non_interactive_backchannel(&RiskProfileConfig::default());
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let cancel = CancellationToken::new();
        let ctx = TurnCtx {
            observer: &observer,
            provider_name: "test",
            model: "test-model",
            context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
            temperature: None,
            approval: Some(&approval),
            session_prompt_approval_required: false,
            channel_name: "rpc",
            channel_reply_target: Some("operator"),
            cancellation_token: Some(&cancel),
            on_delta: None,
            event_tx: None,
            hooks: None,
            dedup_exempt_tools: &[],
            pacing: &pacing,
            strict_tool_parsing: false,
            channel: Some(&channel),
            draft_reasoning: StreamReasoningMode::Status,
            turn_id: "turn-approval",
            agent_alias: Some("default"),
            parent_agent_alias: None,
            serving_provider_name: None,
            serving_model: None,
            channel_alias: None,
            channel_thread_ts: None,
        };

        let arguments = serde_json::json!({"command": "sleep 60"});
        let approval_wait = gate_tool_approval(
            &ctx,
            "shell",
            &arguments,
            0,
            zeroclaw_api::channel::ApprovalPosition { index: 1, total: 1 },
        );
        tokio::pin!(approval_wait);
        tokio::select! {
            outcome = &mut approval_wait => panic!("approval completed before cancellation: {}", matches!(outcome, ApprovalGateOutcome::Cancelled)),
            notified = writer_rx.recv() => notified.expect("approval request notification"),
        };
        assert!(pending.load(Ordering::SeqCst));

        cancel.cancel();
        assert!(matches!(
            approval_wait.await,
            ApprovalGateOutcome::Cancelled
        ));
        assert!(
            !pending.load(Ordering::SeqCst),
            "cancelling the turn must drop the stale approval responder"
        );
    }

    impl Attributable for CapturingApprovalChannel {
        fn role(&self) -> Role {
            Role::Channel(ChannelKind::Webhook)
        }

        fn alias(&self) -> &str {
            "capturing-approval"
        }
    }

    #[async_trait::async_trait]
    impl Channel for CapturingApprovalChannel {
        fn name(&self) -> &str {
            "capturing-approval"
        }

        async fn send(&self, _message: &SendMessage) -> anyhow::Result<()> {
            Ok(())
        }

        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn request_approval_attributed(
            &self,
            _recipient: &str,
            request: &ChannelApprovalRequest,
        ) -> anyhow::Result<Option<AttributedApprovalResponse>> {
            self.requests.lock().push(request.clone());
            if self.delivery_error {
                anyhow::bail!("synthetic approval delivery failure");
            }
            Ok(self.response.clone().map(|response| {
                let mut attributed = AttributedApprovalResponse::operator(response);
                attributed.source = self.source;
                attributed
            }))
        }
    }

    #[tokio::test]
    async fn absent_session_prompt_capability_is_denied() {
        let observer = NoopObserver;
        let pacing = PacingConfig::default();
        let ctx = test_ctx(&observer, &pacing, None, None);
        let outcome = gate_tool_approval(
            &ctx,
            "session_prompt_list",
            &serde_json::json!({}),
            0,
            zeroclaw_api::channel::ApprovalPosition { index: 1, total: 1 },
        )
        .await;
        let ApprovalGateOutcome::Deny(result) = outcome else {
            panic!("an absent capability must fail closed");
        };
        assert!(!result.success);
        assert_eq!(
            result.output,
            crate::i18n::get_required_cli_string("session-prompt-context-unavailable")
        );
    }

    #[tokio::test]
    async fn unsupported_session_prompt_calls_never_request_approval() {
        let marker = "synthetic-sop-private-proposal";
        for required in [true, false] {
            for tool in zeroclaw_api::SESSION_PROMPT_TOOL_NAMES {
                let channel = CapturingApprovalChannel {
                    response: Some(ChannelApprovalResponse::Approve),
                    source: ApprovalSource::Operator,
                    delivery_error: false,
                    requests: Mutex::new(Vec::new()),
                };
                let approval =
                    ApprovalManager::for_non_interactive_backchannel(&RiskProfileConfig::default());
                let observer = NoopObserver;
                let pacing = PacingConfig::default();
                let mut ctx = test_ctx(&observer, &pacing, Some(&approval), Some(&channel));
                ctx.session_prompt_approval_required = required;
                // Same-agent SOP steps inherit the parent's session identity,
                // but deliberately scope away its prompt-tool capability.
                let outcome = zeroclaw_api::TOOL_LOOP_SESSION_ID
                    .scope(
                        Some("parent-chat-session".into()),
                        zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED.scope(false, async {
                            gate_tool_approval(
                                &ctx,
                                tool,
                                &serde_json::json!({"id": "task", "content": marker}),
                                0,
                                zeroclaw_api::channel::ApprovalPosition { index: 1, total: 1 },
                            )
                            .await
                        }),
                    )
                    .await;
                let ApprovalGateOutcome::Deny(result) = outcome else {
                    panic!("unsupported prompt calls must be rejected before approval");
                };
                assert!(!result.success);
                assert!(!result.output.contains(marker));
                assert!(channel.requests.lock().is_empty());
                assert!(approval.audit_log().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn unavailable_or_failed_strict_delivery_is_not_an_operator_refusal() {
        let marker = "session-prompt-private-marker";
        for (delivery_error, reason_key) in [
            (false, "session-prompt-approval-unavailable"),
            (true, "session-prompt-approval-delivery-failed"),
        ] {
            let channel = CapturingApprovalChannel {
                response: None,
                source: ApprovalSource::Operator,
                delivery_error,
                requests: Mutex::new(Vec::new()),
            };
            let approval =
                ApprovalManager::for_non_interactive_backchannel(&RiskProfileConfig::default());
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let ctx = test_ctx(&observer, &pacing, Some(&approval), Some(&channel));
            let outcome = zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
                .scope(
                    true,
                    zeroclaw_api::TOOL_LOOP_SESSION_ID.scope(
                        Some("approval-test-session".into()),
                        async {
                            gate_tool_approval(
                                &ctx,
                                "session_prompt_set",
                                &serde_json::json!({"id": "task", "content": marker}),
                                0,
                                zeroclaw_api::channel::ApprovalPosition { index: 1, total: 1 },
                            )
                            .await
                        },
                    ),
                )
                .await;
            let ApprovalGateOutcome::Deny(result) = outcome else {
                panic!("unsupported strict delivery must deny the mutation");
            };
            assert!(!result.success);
            assert!(
                result
                    .output
                    .contains(&crate::i18n::get_required_cli_string(reason_key,))
            );
            assert!(
                !result
                    .output
                    .contains("one-time operator approval was not granted")
            );
            assert!(!result.output.contains(marker));
            let audit = approval.audit_log();
            assert_eq!(audit.len(), 1);
            assert!(
                audit
                    .iter()
                    .all(|entry| !entry.arguments_summary.contains(marker))
            );
            let requests = channel.requests.lock();
            assert_eq!(requests.len(), 1);
            assert!(requests[0].strict_session_prompt_approval);
        }
    }

    #[tokio::test]
    async fn session_prompt_gate_preserves_runtime_denial_provenance() {
        let marker = "session-prompt-private-marker";
        for source in [
            ApprovalSource::Operator,
            ApprovalSource::Unavailable,
            ApprovalSource::Unreachable,
            ApprovalSource::TimedOut,
        ] {
            for response in [
                ChannelApprovalResponse::Approve,
                ChannelApprovalResponse::Deny,
            ] {
                let should_approve = source == ApprovalSource::Operator
                    && matches!(response, ChannelApprovalResponse::Approve);
                let channel = CapturingApprovalChannel {
                    response: Some(response),
                    source,
                    delivery_error: false,
                    requests: Mutex::new(Vec::new()),
                };
                let approval =
                    ApprovalManager::for_non_interactive_backchannel(&RiskProfileConfig::default());
                let observer = NoopObserver;
                let pacing = PacingConfig::default();
                let ctx = test_ctx(&observer, &pacing, Some(&approval), Some(&channel));
                let outcome = zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
                    .scope(
                        true,
                        zeroclaw_api::TOOL_LOOP_SESSION_ID.scope(
                            Some("approval-test-session".into()),
                            async {
                                gate_tool_approval(
                                    &ctx,
                                    "session_prompt_set",
                                    &serde_json::json!({"id": "task", "content": marker}),
                                    0,
                                    zeroclaw_api::channel::ApprovalPosition { index: 1, total: 1 },
                                )
                                .await
                            },
                        ),
                    )
                    .await;
                if should_approve {
                    assert!(matches!(
                        outcome,
                        ApprovalGateOutcome::Proceed { approved: true }
                    ));
                } else {
                    let ApprovalGateOutcome::Deny(result) = outcome else {
                        panic!("only an explicit one-time operator approval may proceed");
                    };
                    assert!(!result.success);
                    assert!(!result.output.contains(marker));
                    assert_eq!(
                        result.output.contains("no operator decision was available"),
                        source.is_runtime_fail_closed(),
                    );
                    assert_eq!(
                        result
                            .output
                            .contains("one-time operator approval was not granted"),
                        !source.is_runtime_fail_closed(),
                    );
                }
                let audit = approval.audit_log();
                assert_eq!(audit.len(), 1);
                assert!(!audit[0].arguments_summary.contains(marker));
            }
        }
    }

    #[tokio::test]
    async fn generic_approval_exports_metadata_not_prompt_body_for_every_decision() {
        let marker = "session-prompt-private-marker";
        for response in [
            Some(ChannelApprovalResponse::Approve),
            Some(ChannelApprovalResponse::Deny),
            Some(ChannelApprovalResponse::DenyWithEdit {
                replacement: format!("replacement: {marker}"),
            }),
            None,
        ] {
            let channel = CapturingApprovalChannel {
                response,
                source: ApprovalSource::Operator,
                delivery_error: false,
                requests: Mutex::new(Vec::new()),
            };
            let approval = ApprovalManager::for_non_interactive_backchannel(
                &zeroclaw_config::schema::RiskProfileConfig::default(),
            );
            let observer = NoopObserver;
            let pacing = PacingConfig::default();
            let ctx = TurnCtx {
                observer: &observer,
                provider_name: "test-provider",
                model: "test-model",
                context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
                temperature: None,
                approval: Some(&approval),
                // Exercise the relaxed dedicated-confirmation policy. Ordinary
                // supervised approval must still redact its generic exports.
                session_prompt_approval_required: false,
                channel_name: "test-channel",
                channel_reply_target: Some("operator"),
                channel_alias: None,
                channel_thread_ts: None,
                cancellation_token: None,
                on_delta: None,
                event_tx: None,
                hooks: None,
                dedup_exempt_tools: &[],
                pacing: &pacing,
                strict_tool_parsing: false,
                channel: Some(&channel),
                draft_reasoning: StreamReasoningMode::Off,
                turn_id: "test-turn",
                agent_alias: None,
                parent_agent_alias: None,
                serving_provider_name: None,
                serving_model: None,
            };

            let _ = zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
                .scope(
                    true,
                    gate_tool_approval(
                        &ctx,
                        "session_prompt_set",
                        &serde_json::json!({"id": "task", "content": marker}),
                        0,
                        zeroclaw_api::channel::ApprovalPosition { index: 1, total: 1 },
                    ),
                )
                .await;

            let requests = channel.requests.lock();
            assert_eq!(requests.len(), 1);
            let request = &requests[0];
            assert!(
                !request.arguments_summary.contains(marker)
                    && !request
                        .raw_arguments
                        .as_ref()
                        .is_some_and(|arguments| arguments.to_string().contains(marker)),
                "generic channel approval must not receive the opaque body"
            );
            assert_eq!(
                request.raw_arguments.as_ref().unwrap()["attachment_id"],
                "task"
            );
            assert!(request.raw_arguments.as_ref().unwrap()["content_sha256"].is_string());
            assert!(
                approval.audit_log().iter().all(|entry| {
                    !entry.arguments_summary.contains(marker)
                        && !format!("{:?}", entry.decision).contains(marker)
                }),
                "approval audit must not receive the opaque body"
            );
        }
    }

    #[tokio::test]
    async fn session_prompt_confirmation_binds_session_id_content_and_digest() {
        let summary = zeroclaw_api::TOOL_LOOP_SESSION_ID
            .scope(
                Some("matrix:room:thread".to_string()),
                async {
                    session_prompt_approval_summary(
                        "session_prompt_set",
                        &serde_json::json!({"id": "current-task", "content": "Finish RFC reconciliation."}),
                    )
                    .unwrap()
                },
            )
            .await;

        assert!(summary.contains("action: set"));
        assert!(summary.contains("storage_domain: sqlite chat session prompts"));
        assert!(summary.contains("session_id: \"matrix:room:thread\""));
        assert!(summary.contains("attachment_id: current-task"));
        assert!(summary.contains("content_escaped: \"Finish RFC reconciliation.\""));
        assert!(summary.contains(
            "content_sha256: 16e48f498e379a0e5530eb194069ef5ce3f2133b53b6bdd28c80472425e552de"
        ));
    }

    #[tokio::test]
    async fn session_prompt_confirmation_escapes_control_characters() {
        let summary = zeroclaw_api::TOOL_LOOP_SESSION_ID
            .scope(Some("session".to_string()), async {
                session_prompt_approval_summary(
                    "session_prompt_set",
                    &serde_json::json!({"id": "task", "content": "first\n\u{001b}[2J"}),
                )
                .unwrap()
            })
            .await;

        assert!(summary.contains("content_escaped: \"first\\n\\u{001B}[2J\""));
        assert!(!summary.contains('\u{001b}'));
    }

    #[tokio::test]
    async fn session_prompt_confirmation_escapes_session_identifier_controls() {
        let summary = zeroclaw_api::TOOL_LOOP_SESSION_ID
            .scope(Some("session\n\u{001b}[2J\u{202e}x".to_string()), async {
                session_prompt_approval_summary(
                    "session_prompt_delete",
                    &serde_json::json!({"id": "task"}),
                )
            })
            .await
            .expect("the confirmation summary should render safely");

        assert!(summary.contains("session_id: \"session\\n\\u{001B}[2J\\u{202E}x\""));
        assert!(!summary.contains('\u{001b}'));
        assert!(!summary.contains('\u{202e}'));
    }

    #[test]
    fn session_prompt_preview_escapes_c1_and_bidi_controls() {
        let preview = escape_prompt_preview("a\u{009b}2J\u{061c}\u{202e}txt");
        assert_eq!(preview, "\"a\\u{009B}2J\\u{061C}\\u{202E}txt\"");
        assert!(!preview.contains('\u{009b}'));
        assert!(!preview.contains('\u{061c}'));
        assert!(!preview.contains('\u{202e}'));
    }

    #[test]
    fn session_prompt_preview_exposes_invisible_unicode_without_mutating_content() {
        // Representatives of every Unicode 17 Cf/default-ignorable range,
        // including reserved default-ignorables, not only the reported tags.
        let invisible = [
            '\u{00ad}',
            '\u{034f}',
            '\u{0600}',
            '\u{061c}',
            '\u{06dd}',
            '\u{070f}',
            '\u{0890}',
            '\u{08e2}',
            '\u{115f}',
            '\u{17b4}',
            '\u{180b}',
            '\u{180e}',
            '\u{180f}',
            '\u{200b}',
            '\u{202a}',
            '\u{2060}',
            '\u{2065}',
            '\u{2066}',
            '\u{3164}',
            '\u{fe00}',
            '\u{feff}',
            '\u{ffa0}',
            '\u{fff0}',
            '\u{fff9}',
            '\u{110bd}',
            '\u{110cd}',
            '\u{13430}',
            '\u{1bca0}',
            '\u{1d173}',
            '\u{e0000}',
            '\u{e0001}',
            '\u{e0020}',
            '\u{e0041}',
            '\u{e0080}',
            '\u{e0100}',
            '\u{e01f0}',
            '\u{e0fff}',
        ];
        for ch in invisible {
            let content = format!("Keep task.{ch}");
            let (_, stored) =
                zeroclaw_infra::session_prompts::validate_prompt("task", &content).unwrap();
            assert_eq!(
                escape_prompt_preview(&content),
                format!("\"Keep task.\\u{{{:04X}}}\"", ch as u32),
                "invisible character U+{:04X} must be inspectable",
                ch as u32,
            );
            assert_eq!(stored, content);
            let rendered = zeroclaw_infra::session_prompts::render_session_prompts(&[
                zeroclaw_infra::session_prompts::SessionPrompt {
                    updated_at: String::new(),
                    id: "task".into(),
                    content: stored,
                },
            ]);
            assert!(
                rendered.contains(ch),
                "model context must retain original content"
            );
        }
        assert_eq!(
            escape_prompt_preview("Завдання: café 日本語 🙂"),
            "\"Завдання: café 日本語 🙂\""
        );
    }

    #[test]
    fn session_prompt_preview_unicode_table_matches_complete_properties() {
        // Independent property tables from our existing regex dependency,
        // not a duplicate of the production ranges or a few chosen samples.
        let invisible = regex::Regex::new(r"[\p{Cf}\p{Default_Ignorable_Code_Point}]").unwrap();
        let mut bytes = [0; 4];
        for ch in (0..=0x10ffff).filter_map(char::from_u32) {
            assert_eq!(
                is_invisible_prompt_character(ch),
                invisible.is_match(ch.encode_utf8(&mut bytes)),
                "Unicode property mismatch at U+{:04X}",
                ch as u32,
            );
        }
    }

    #[test]
    fn session_prompt_confirmation_rejects_persistent_and_runtime_decisions() {
        assert!(is_one_time_session_prompt_approval(
            &AttributedApprovalResponse::operator(ChannelApprovalResponse::Approve)
        ));
        assert!(!is_one_time_session_prompt_approval(
            &AttributedApprovalResponse::operator(ChannelApprovalResponse::AlwaysApprove)
        ));
        assert!(!is_one_time_session_prompt_approval(
            &AttributedApprovalResponse::from_runtime(
                ChannelApprovalResponse::Approve,
                ApprovalSource::TimedOut,
            )
        ));
    }

    #[test]
    fn generic_session_prompt_approval_arguments_keep_identity_without_content() {
        let marker = "session-prompt-private-marker";
        let args = generic_approval_arguments(
            "session_prompt_set",
            &serde_json::json!({"id": "current-task", "content": marker}),
        );

        assert_eq!(args["action"], "set");
        assert_eq!(args["attachment_id"], "current-task");
        assert!(args["content_sha256"].as_str().is_some());
        assert!(!args.to_string().contains(marker));
    }

    #[test]
    fn session_prompt_mutation_vocabulary_excludes_list() {
        assert!(is_session_prompt_mutation("session_prompt_set"));
        assert!(is_session_prompt_mutation("session_prompt_delete"));
        assert!(!is_session_prompt_mutation("session_prompt_list"));
    }

    #[test]
    fn generic_session_prompt_approval_arguments_do_not_hash_invalid_content() {
        let marker = "x".repeat(zeroclaw_infra::session_prompts::MAX_SESSION_PROMPT_BYTES + 1);
        let args = generic_approval_arguments(
            "session_prompt_set",
            &serde_json::json!({"id": "current-task", "content": marker}),
        );

        assert!(args["content_sha256"].is_null());
        assert!(!args.to_string().contains(&marker));
    }

    #[tokio::test]
    async fn session_prompt_confirmation_canonicalizes_attachment_ids() {
        let result = zeroclaw_api::TOOL_LOOP_SESSION_ID
            .scope(Some("matrix:room:thread".to_string()), async {
                session_prompt_approval_summary(
                    "session_prompt_delete",
                    &serde_json::json!({"id": " task "}),
                )
            })
            .await;
        assert!(result.unwrap().contains("attachment_id: task"));
    }
}
