//! WebSocket-backed [`Channel`] implementation that surfaces tool approval
//! prompts to the gateway client and waits for the operator's decision.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;
use zeroclaw_api::agent::TurnEvent;
use zeroclaw_api::channel::{
    ApprovalSource, AttributedApprovalResponse, Channel, ChannelApprovalRequest,
    ChannelApprovalResponse, ChannelMessage, SendMessage,
};

/// A parked approval and the policy marker needed when a response arrives.
pub struct PendingApproval {
    pub(crate) sender: oneshot::Sender<ChannelApprovalResponse>,
    pub(crate) strict_session_prompt_approval: bool,
}

/// Shared map keyed by `request_id`. Consumed by the receive loop to resolve
/// the oneshot when an `approval_response` frame arrives.
pub type PendingApprovals = Arc<Mutex<HashMap<String, PendingApproval>>>;

/// Construct an empty pending-approvals registry for a fresh connection.
pub fn new_pending_approvals() -> PendingApprovals {
    Arc::new(Mutex::new(HashMap::new()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApprovalResolution {
    /// The request id is unknown or has already been retired.
    Unknown,
    /// A stale client requested the unsupported persistent action. The
    /// one-shot request remains parked so the client can retry with `approve`.
    RejectedPersistentAction,
    /// The request was consumed and its response was delivered (or its
    /// receiver had already gone away).
    Resolved,
}

/// Resolve a WebSocket approval without consuming a strict session-prompt
/// request when an old client submits the unsupported `always` action.
pub(crate) fn resolve_pending_approval(
    pending: &PendingApprovals,
    request_id: &str,
    response: ChannelApprovalResponse,
) -> ApprovalResolution {
    let mut map = pending.lock();
    if map.get(request_id).is_some_and(|entry| {
        entry.strict_session_prompt_approval
            && matches!(response, ChannelApprovalResponse::AlwaysApprove)
    }) {
        return ApprovalResolution::RejectedPersistentAction;
    }
    let Some(entry) = map.remove(request_id) else {
        return ApprovalResolution::Unknown;
    };
    let _ = entry.sender.send(response);
    ApprovalResolution::Resolved
}

/// Whether the client may render the persistent `always` action for a parked
/// request. The policy marker lives with the pending request, not with the
/// tool name: `session_prompt_approval = "disabled"` deliberately keeps the
/// ordinary approval affordance for the same tools. Missing registry state is
/// fail-closed, because an approval frame without a binding must not invent a
/// persistent action.
pub(crate) fn allow_always(pending: &PendingApprovals, request_id: &str) -> bool {
    pending
        .lock()
        .get(request_id)
        .is_some_and(|entry| !entry.strict_session_prompt_approval)
}

/// `Channel` implementation that emits approval frames over a connection's
/// existing `event_tx` and parks on a oneshot until the matching response
/// arrives or `timeout` elapses.
pub struct WsApprovalChannel {
    event_tx: mpsc::Sender<TurnEvent>,
    pending: PendingApprovals,
    timeout: Duration,
}

impl WsApprovalChannel {
    pub fn new(
        event_tx: mpsc::Sender<TurnEvent>,
        pending: PendingApprovals,
        timeout: Duration,
    ) -> Self {
        Self {
            event_tx,
            pending,
            timeout,
        }
    }
}

impl ::zeroclaw_api::attribution::Attributable for WsApprovalChannel {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Channel(
            ::zeroclaw_api::attribution::ChannelKind::Webhook,
        )
    }
    fn alias(&self) -> &str {
        "ws_approval"
    }
}

#[async_trait]
impl Channel for WsApprovalChannel {
    fn name(&self) -> &str {
        "ws"
    }

    async fn send(&self, _message: &SendMessage) -> anyhow::Result<()> {
        // The gateway WS path streams agent output via TurnEvent::Chunk /
        // ::Thinking / ::ToolCall / ::ToolResult; it does not deliver
        // free-form `send()` messages. Returning Ok here keeps any caller
        // that probes for a generic delivery target from erroring out.
        Ok(())
    }

    /// `send` above is a deliberate no-op (see comment). Surfaces that must
    /// genuinely deliver — `poll`'s formatted-text fallback and
    /// `escalate_to_human` — check this so they fail honestly instead of
    /// claiming success for a message that was never rendered.
    fn supports_outbound_send(&self) -> bool {
        false
    }

    async fn listen(&self, _tx: mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        // The gateway WS path does not act as a message source for the
        // channel orchestrator; turns are driven directly by the WS
        // handler loop. Listen is a no-op for this transport.
        Ok(())
    }

    fn supports_free_form_ask(&self) -> bool {
        false
    }

    /// The web dashboard has no choice prompt yet, so nothing is ever drawn
    /// for a choice question. The trait default `Ok(None)` would read
    /// to `ask_user` as the user dismissing a question they never saw, so
    /// refuse instead and let the caller fail fast.
    async fn request_choice(
        &self,
        _question: &str,
        _choices: &[String],
        _timeout: Duration,
    ) -> anyhow::Result<Option<String>> {
        anyhow::bail!("the web dashboard cannot show choice questions yet")
    }

    /// Delegates to [`Self::request_approval_attributed`] and drops the
    /// provenance, so the prompt/timeout logic lives in exactly one place.
    async fn request_approval(
        &self,
        recipient: &str,
        request: &ChannelApprovalRequest,
    ) -> anyhow::Result<Option<ChannelApprovalResponse>> {
        Ok(self
            .request_approval_attributed(recipient, request)
            .await?
            .map(|attributed| attributed.response))
    }

    async fn request_approval_attributed(
        &self,
        _recipient: &str,
        request: &ChannelApprovalRequest,
    ) -> anyhow::Result<Option<AttributedApprovalResponse>> {
        let request_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        let strict_session_prompt_approval =
            zeroclaw_api::is_strict_session_prompt_approval(request);
        self.pending.lock().insert(
            request_id.clone(),
            PendingApproval {
                sender: tx,
                strict_session_prompt_approval,
            },
        );

        let event = TurnEvent::ApprovalRequest {
            request_id: request_id.clone(),
            tool_name: request.tool_name.clone(),
            arguments_summary: request.arguments_summary.clone(),
            timeout_secs: self.timeout.as_secs(),
        };
        if self.event_tx.send(event).await.is_err() {
            // Forward task has gone away; the WS is closing. Clean up the
            // pending entry and let the agent's caller treat this the same
            // as any other channel that returns None: fall through to
            // auto-deny per ApprovalManager policy.
            self.pending.lock().remove(&request_id);
            return Ok(None);
        }

        match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(decision)) => Ok(Some(AttributedApprovalResponse::operator(decision))),
            Ok(Err(_)) => {
                // Sender dropped without responding (connection closed
                // mid-prompt). Treat as deny rather than None so the agent
                // does not silently fall back to "no channel handled this" —
                // but mark it Unreachable, because nobody answered.
                self.pending.lock().remove(&request_id);
                Ok(Some(AttributedApprovalResponse::from_runtime(
                    ChannelApprovalResponse::Deny,
                    ApprovalSource::Unreachable,
                )))
            }
            Err(_) => {
                // Timeout: pop and deny. Mirrors Telegram / Slack behaviour
                // when the operator does not tap a button in time. This deny is
                // the runtime's, not the operator's.
                self.pending.lock().remove(&request_id);
                Ok(Some(AttributedApprovalResponse::from_runtime(
                    ChannelApprovalResponse::Deny,
                    ApprovalSource::TimedOut,
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn ws_approval_channel_declines_free_form_ask() {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let pending = new_pending_approvals();
        let channel = WsApprovalChannel::new(tx, pending, Duration::from_secs(30));
        assert!(
            !channel.supports_free_form_ask(),
            "WsApprovalChannel must refuse free-form ask_user; \
             its send() is a no-op and listen() drops immediately"
        );
    }

    /// A dashboard chat has no choice prompt, so a choice question must fail
    /// rather than come back as `Ok(None)`, which `ask_user` reports as the
    /// user dismissing it. Nothing may be sent to the client either.
    #[tokio::test]
    async fn ws_approval_channel_refuses_choice_questions() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let pending = new_pending_approvals();
        let channel = WsApprovalChannel::new(tx, Arc::clone(&pending), Duration::from_secs(30));

        let err = channel
            .request_choice(
                "Pick one",
                &["Yes".to_string(), "No".to_string()],
                Duration::from_secs(30),
            )
            .await
            .expect_err("the dashboard cannot show a choice question");
        assert!(
            err.to_string().contains("cannot show choice questions"),
            "unexpected error: {err}"
        );
        assert!(rx.try_recv().is_err(), "nothing may reach the client");
        assert!(pending.lock().is_empty());
    }

    /// End to end through the real tool: `ask_user` with choices on the `wss`
    /// back-channel is a failure, never a `DISMISSED` success.
    #[tokio::test]
    async fn ask_user_with_choices_on_the_dashboard_fails_instead_of_reporting_a_dismissal() {
        use zeroclaw_api::tool::Tool;

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let channel: Arc<dyn Channel> = Arc::new(WsApprovalChannel::new(
            tx,
            new_pending_approvals(),
            Duration::from_secs(30),
        ));
        let channels = Arc::new(parking_lot::RwLock::new(HashMap::from([(
            "wss".to_string(),
            channel,
        )])));
        let tool = zeroclaw_tools::ask_user::AskUserTool::new(
            Arc::new(zeroclaw_config::policy::SecurityPolicy::default()),
            channels,
        );

        let result = tool
            .execute(serde_json::json!({
                "question": "Pick one",
                "choices": ["Yes", "No"],
                "timeout_secs": 30
            }))
            .await
            .expect("ask_user reports channel errors in its result");

        assert!(!result.success, "a question nobody saw is not answered");
        let error = result.error.expect("the failure carries an error");
        assert!(
            error.contains("the web dashboard cannot show choice questions yet"),
            "unexpected error: {error}"
        );
        assert!(
            !result.output.to_string().contains("DISMISSED"),
            "must not tell the agent the user dismissed it"
        );
        assert!(rx.try_recv().is_err(), "nothing may reach the client");
    }

    fn approval_request() -> ChannelApprovalRequest {
        ChannelApprovalRequest {
            tool_name: "file_write".to_string(),
            arguments_summary: "path=a.txt".to_string(),
            raw_arguments: None,
            position: None,
            strict_session_prompt_approval: false,
        }
    }

    #[test]
    fn websocket_action_visibility_uses_parked_policy_not_tool_name() {
        let pending = new_pending_approvals();
        let (strict_tx, _strict_rx) = tokio::sync::oneshot::channel();
        let (ordinary_tx, _ordinary_rx) = tokio::sync::oneshot::channel();
        pending.lock().insert(
            "strict".to_string(),
            PendingApproval {
                sender: strict_tx,
                strict_session_prompt_approval: true,
            },
        );
        pending.lock().insert(
            "ordinary".to_string(),
            PendingApproval {
                sender: ordinary_tx,
                strict_session_prompt_approval: false,
            },
        );

        assert!(!allow_always(&pending, "strict"));
        assert!(allow_always(&pending, "ordinary"));
        assert!(!allow_always(&pending, "missing"));
    }

    #[test]
    fn stale_always_is_rejected_without_consuming_strict_request() {
        let pending = new_pending_approvals();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        pending.lock().insert(
            "strict".to_string(),
            PendingApproval {
                sender: tx,
                strict_session_prompt_approval: true,
            },
        );

        assert_eq!(
            resolve_pending_approval(&pending, "strict", ChannelApprovalResponse::AlwaysApprove,),
            ApprovalResolution::RejectedPersistentAction
        );
        assert!(pending.lock().contains_key("strict"));
    }

    /// The operator never taps anything and the prompt times out. The channel
    /// still synthesizes `Some(Deny)` so the agent does not fall through to
    /// "no channel handled this" — but that deny is the RUNTIME's, and the
    /// provenance has to say so. Before this, the identical `Some(Deny)` was
    /// reported to the model as "Denied by user." on a run where no human was
    /// ever asked.
    #[tokio::test]
    async fn timed_out_prompt_denies_with_runtime_provenance() {
        // Keep the receiver alive so the send succeeds and we reach the timeout
        // rather than the "forward task gone" early return.
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let pending = new_pending_approvals();
        let channel = WsApprovalChannel::new(tx, pending, Duration::from_millis(50));

        let attributed = channel
            .request_approval_attributed("operator", &approval_request())
            .await
            .expect("timeout is not an error")
            .expect("a timeout still yields a deny, not None");

        assert_eq!(attributed.response, ChannelApprovalResponse::Deny);
        assert_eq!(
            attributed.source,
            ApprovalSource::TimedOut,
            "a prompt nobody answered is not an operator decision"
        );
        assert!(attributed.source.is_runtime_fail_closed());
    }

    /// The connection closes mid-prompt: the pending sender is dropped. Same
    /// contract as the timeout — a deny, but not the operator's.
    #[tokio::test]
    async fn dropped_responder_denies_with_runtime_provenance() {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let pending = new_pending_approvals();
        let channel = WsApprovalChannel::new(tx, Arc::clone(&pending), Duration::from_secs(30));

        let call = async {
            channel
                .request_approval_attributed("operator", &approval_request())
                .await
        };
        // Drop the registered oneshot sender out from under the waiter, which is
        // what a closing WebSocket does.
        let dropper = async {
            for _ in 0..100 {
                {
                    let mut guard = pending.lock();
                    if let Some(key) = guard.keys().next().cloned() {
                        guard.remove(&key);
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let (result, ()) = tokio::join!(call, dropper);

        let attributed = result
            .expect("a dropped responder is not an error")
            .expect("a dropped responder still yields a deny, not None");
        assert_eq!(attributed.response, ChannelApprovalResponse::Deny);
        assert_eq!(
            attributed.source,
            ApprovalSource::Unreachable,
            "a responder that went away is not an operator decision"
        );
    }

    /// The legacy entry point must keep its existing shape: provenance is an
    /// addition, not a change to what `request_approval` returns.
    #[tokio::test]
    async fn legacy_request_approval_still_returns_a_bare_deny_on_timeout() {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let pending = new_pending_approvals();
        let channel = WsApprovalChannel::new(tx, pending, Duration::from_millis(50));

        let response = channel
            .request_approval("operator", &approval_request())
            .await
            .expect("timeout is not an error");
        assert_eq!(response, Some(ChannelApprovalResponse::Deny));
    }
}
