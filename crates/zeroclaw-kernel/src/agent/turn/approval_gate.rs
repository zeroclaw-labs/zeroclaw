//! The per-tool-call approval gate: CLI prompt, channel inline approval, or
//! auto-deny, plus decision recording.

use super::context::TurnCtx;
use super::events::StreamDelta;
use super::redact::scrub_credentials;
use crate::agent::tool_execution::ToolExecutionOutcome;
use crate::approval::{ApprovalRequest, ApprovalRequirement, ApprovalResponse};
use std::time::Duration;

pub(crate) enum ApprovalGateOutcome {
    Proceed { approved: bool },
    Deny(ToolExecutionOutcome),
    Replace(ToolExecutionOutcome),
    Cancelled,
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
    let mut approval_requirement = ctx
        .approval
        .map(|mgr| mgr.approval_requirement(tool_name))
        .unwrap_or(ApprovalRequirement::NotRequired);
    if let Some(mgr) = ctx.approval
        && approval_requirement == ApprovalRequirement::Prompt
    {
        let request = ApprovalRequest {
            tool_name: tool_name.to_string(),
            arguments: tool_args.clone(),
        };

        // Interactive CLI: prompt the operator.
        // Non-interactive (channels): try the channel's inline
        // approval (e.g. Telegram inline keyboard) before falling
        // back to auto-deny.
        let (decision, decided_by, unanswerable) = if mgr.is_non_interactive() {
            let attributed = if let Some(ch) = ctx.channel {
                let arguments_summary = crate::approval::summarize_args(&request.arguments);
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
            (decision, decided_by, unanswerable)
        } else {
            match mgr.prompt_cli(&request) {
                Ok(decision) => (decision, None, false),
                Err(_) => (ApprovalResponse::No, None, true),
            }
        };

        let decision_channel = decided_by.unwrap_or_else(|| ctx.channel_name.to_string());
        mgr.record_decision(tool_name, tool_args, &decision, &decision_channel);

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
                        "arguments": scrub_credentials(&tool_args.to_string()),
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
                        "arguments": scrub_credentials(&tool_args.to_string()),
                        "replaced": true,
                        "output": scrub_credentials(replacement),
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

#[cfg(test)]
mod tests {
    use super::{ApprovalGateOutcome, gate_tool_approval};
    use crate::agent::turn::context::TurnCtx;
    use crate::approval::ApprovalManager;
    use crate::observability::NoopObserver;
    use crate::security::AutonomyLevel;
    use async_trait::async_trait;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use zeroclaw_api::attribution::{Attributable, ChannelKind, Role};
    use zeroclaw_api::channel::{
        Channel, ChannelApprovalRequest, ChannelApprovalResponse, ChannelMessage, SendMessage,
    };
    use zeroclaw_config::schema::{PacingConfig, RiskProfileConfig, StreamReasoningMode};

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

        async fn request_approval(
            &self,
            _recipient: &str,
            request: &ChannelApprovalRequest,
        ) -> anyhow::Result<Option<ChannelApprovalResponse>> {
            self.approval_requests.fetch_add(1, Ordering::SeqCst);
            self.threads.lock().unwrap().push(request.thread_ts.clone());
            Ok(Some(ChannelApprovalResponse::Approve))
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
}
