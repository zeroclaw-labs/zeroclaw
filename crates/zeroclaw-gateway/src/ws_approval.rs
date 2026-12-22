//! WebSocket-backed [`Channel`] implementation that surfaces tool approval
//! prompts to the gateway client and waits for the operator's decision.
//!
//! A client that connects with the `ask_user` capability also receives
//! questions (`ask_request`) and plain messages (`channel_message`). Without
//! it, only approvals reach the client.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;
use zeroclaw_api::channel::{
    ApprovalSource, AskOutcome, AttributedApprovalResponse, Channel, ChannelApprovalRequest,
    ChannelApprovalResponse, ChannelMessage, SendMessage,
};

/// A parked approval and the policy marker needed when a response arrives.
pub struct PendingApproval {
    pub(crate) sender: oneshot::Sender<ChannelApprovalResponse>,
    pub(crate) strict_session_prompt_approval: bool,
}

/// How long `send` waits for the socket loop to confirm the write.
const WS_SEND_ACK_TIMEOUT: Duration = Duration::from_secs(10);

const NO_CHOICE_PROMPT: &str = "the web dashboard cannot show choice questions yet";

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

/// A question waiting for its `ask_response` frame.
pub struct PendingAsk {
    /// The offered options; empty for a free-form question.
    choices: Vec<String>,
    tx: oneshot::Sender<AskOutcome>,
}

/// Pending questions keyed by `request_id`. Removing an entry without
/// answering it fails the waiting tool at once.
pub type PendingAsks = Arc<Mutex<HashMap<String, PendingAsk>>>;

/// Construct an empty pending-ask registry for a fresh connection.
pub fn new_pending_asks() -> PendingAsks {
    Arc::new(Mutex::new(HashMap::new()))
}

/// What the channel hands to the connection's socket loop to write.
///
/// Deliberately not `Debug`: questions and messages must not reach the logs.
pub enum WsChannelEvent {
    Approval {
        request_id: String,
        tool_name: String,
        arguments_summary: String,
        /// Redacted, size-limited arguments; see `display_arguments`.
        arguments: Option<serde_json::Value>,
        timeout_secs: u64,
    },
    Ask {
        request_id: String,
        question: String,
        choices: Vec<String>,
        timeout_secs: u64,
    },
    Message {
        content: String,
        /// Fired once the frame is written; dropping it fails the `send`.
        ack: oneshot::Sender<()>,
    },
}

impl WsChannelEvent {
    /// The frame to write to the client. Approval actions use the policy
    /// bound to the pending request in this connection's registry.
    pub fn frame(&self, approvals: &PendingApprovals) -> serde_json::Value {
        match self {
            Self::Approval {
                request_id,
                tool_name,
                arguments_summary,
                arguments,
                timeout_secs,
            } => crate::ws::approval_request_frame(
                request_id,
                tool_name,
                arguments_summary,
                arguments.clone(),
                *timeout_secs,
                allow_always(approvals, request_id),
            ),
            Self::Ask {
                request_id,
                question,
                choices,
                timeout_secs,
            } => serde_json::json!({
                "type": "ask_request",
                "request_id": request_id,
                "question": question,
                "choices": choices,
                "timeout_secs": timeout_secs,
            }),
            Self::Message { content, .. } => serde_json::json!({
                "type": "channel_message",
                "content": content,
            }),
        }
    }

    /// The frame was written to the client.
    pub fn delivered(self) {
        if let Self::Message { ack, .. } = self {
            let _ = ack.send(());
        }
    }

    /// No client will see this event: fail whatever is waiting on it now. A
    /// message fails because its `ack` is dropped with the event.
    pub fn discard(self, approvals: &PendingApprovals, asks: &PendingAsks) {
        match self {
            Self::Approval { request_id, .. } => {
                approvals.lock().remove(&request_id);
            }
            Self::Ask { request_id, .. } => {
                asks.lock().remove(&request_id);
            }
            Self::Message { .. } => {}
        }
    }
}

/// What became of an `ask_response` frame.
#[derive(Debug, PartialEq, Eq)]
pub enum AskResolution {
    /// The waiting question received its outcome.
    Resolved,
    /// The frame is malformed; any question it names stays pending.
    Invalid,
    /// No question is waiting under this `request_id`.
    Unknown,
}

/// Validate an `ask_response` frame and hand its outcome to the waiting
/// question. The frame carries exactly one of `answer` or `dismissed: true`.
pub fn resolve_ask_response(asks: &PendingAsks, frame: &serde_json::Value) -> AskResolution {
    use serde_json::Value;

    let Some(request_id) = frame["request_id"].as_str().filter(|id| !id.is_empty()) else {
        return AskResolution::Invalid;
    };
    let mut asks = asks.lock();
    let Some(ask) = asks.get(request_id) else {
        return AskResolution::Unknown;
    };
    let outcome = match (frame.get("answer"), frame.get("dismissed")) {
        (Some(Value::String(answer)), None | Some(Value::Bool(false)))
            if !answer.is_empty() && (ask.choices.is_empty() || ask.choices.contains(answer)) =>
        {
            AskOutcome::Answered(answer.clone())
        }
        (None, Some(Value::Bool(true))) => AskOutcome::Dismissed,
        _ => return AskResolution::Invalid,
    };
    if let Some(ask) = asks.remove(request_id) {
        // The waiter may have timed out this instant; nothing left to tell.
        let _ = ask.tx.send(outcome);
    }
    AskResolution::Resolved
}

/// Removes a pending question on every exit from `request_answer`, including
/// the future being dropped.
struct PendingAskEntry<'a> {
    asks: &'a PendingAsks,
    request_id: &'a str,
}

impl Drop for PendingAskEntry<'_> {
    fn drop(&mut self) {
        self.asks.lock().remove(self.request_id);
    }
}

/// Largest serialized size of arguments shown in full to an approver.
pub(crate) const DISPLAY_ARGUMENTS_MAX_BYTES: usize = 16 * 1024;

/// Whether `value` serializes to at most `max` bytes. Serialization stops at
/// the first write past the limit, so a huge payload is never built in full.
fn serializes_within(value: &serde_json::Value, max: usize) -> bool {
    struct Budget(usize);
    impl std::io::Write for Budget {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(buf.len())
                .ok_or_else(|| std::io::Error::other("over the display budget"))?;
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Budget(max), value).is_ok()
}

/// The call's arguments for the approval prompt: every value under a
/// secret-looking key, at any depth, becomes `"[redacted]"`. Returns `None`
/// when the arguments, before or after redaction, serialize to more than
/// [`DISPLAY_ARGUMENTS_MAX_BYTES`]; the client then shows the summary. The
/// first check runs before anything is copied, so a large `file_write`
/// payload is neither cloned nor serialized in full.
fn display_arguments(args: &serde_json::Value) -> Option<serde_json::Value> {
    fn redact(value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(map) => serde_json::Value::Object(
                map.iter()
                    .map(|(k, v)| {
                        let v = if zeroclaw_runtime::approval::looks_like_secret_key(k) {
                            serde_json::Value::String("[redacted]".to_string())
                        } else {
                            redact(v)
                        };
                        (k.clone(), v)
                    })
                    .collect(),
            ),
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.iter().map(redact).collect())
            }
            other => other.clone(),
        }
    }
    if !serializes_within(args, DISPLAY_ARGUMENTS_MAX_BYTES) {
        return None;
    }
    let redacted = redact(args);
    serializes_within(&redacted, DISPLAY_ARGUMENTS_MAX_BYTES).then_some(redacted)
}

/// `Channel` implementation that emits frames over a connection's event
/// channel and parks on a oneshot until the matching response arrives or the
/// wait times out.
pub struct WsApprovalChannel {
    event_tx: mpsc::Sender<WsChannelEvent>,
    pending: PendingApprovals,
    pending_asks: PendingAsks,
    /// Budget for an approval prompt. Questions use the tool's own timeout.
    timeout: Duration,
    /// The client declared the `ask_user` capability.
    ask_capable: bool,
}

impl WsApprovalChannel {
    pub fn new(
        event_tx: mpsc::Sender<WsChannelEvent>,
        pending: PendingApprovals,
        pending_asks: PendingAsks,
        timeout: Duration,
        ask_capable: bool,
    ) -> Self {
        Self {
            event_tx,
            pending,
            pending_asks,
            timeout,
            ask_capable,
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

impl std::fmt::Debug for WsApprovalChannel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WsApprovalChannel")
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl zeroclaw_api::tool::CredentialApprover for WsApprovalChannel {
    async fn approve(&self, request: &zeroclaw_api::tool::CredentialApprovalRequest) -> bool {
        let channel_request = ChannelApprovalRequest {
            tool_name: "credential_use".into(),
            arguments_summary: format!(
                "Credential: {:?}; destination: {:?}; operation: {:?}",
                request.credential_alias, request.destination, request.operation
            ),
            raw_arguments: None,
            position: None,
            thread_ts: None,
            strict_session_prompt_approval: false,
        };
        self.request_origin_credential_approval("", &channel_request)
            .await
    }
}

#[async_trait]
impl Channel for WsApprovalChannel {
    fn name(&self) -> &str {
        "ws"
    }

    /// For an `ask_user` client, writes a `channel_message` frame and returns
    /// once the socket loop confirms it.
    ///
    /// Must not be awaited by the socket loop itself: that loop confirms it.
    async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
        if !self.ask_capable {
            // The gateway WS path streams agent output via TurnEvent::Chunk /
            // ::Thinking / ::ToolCall / ::ToolResult; this client takes no
            // free-form messages. Returning Ok here keeps any caller that
            // probes for a generic delivery target from erroring out.
            return Ok(());
        }
        let (ack, written) = oneshot::channel();
        let event = WsChannelEvent::Message {
            content: message.content.clone(),
            ack,
        };
        let delivery = async {
            self.event_tx.send(event).await.ok()?;
            written.await.ok()
        };
        match tokio::time::timeout(WS_SEND_ACK_TIMEOUT, delivery).await {
            Ok(Some(())) => Ok(()),
            Ok(None) => {
                anyhow::bail!("the WebSocket client is gone; the message was not delivered")
            }
            Err(_) => anyhow::bail!(
                "the WebSocket client did not take the message within {} seconds",
                WS_SEND_ACK_TIMEOUT.as_secs()
            ),
        }
    }

    /// Without the capability `send` is a deliberate no-op (see above).
    /// Surfaces that must genuinely deliver — `poll`'s formatted-text fallback
    /// and `escalate_to_human` — check this so they fail honestly instead of
    /// claiming success for a message that was never rendered.
    fn supports_outbound_send(&self) -> bool {
        self.ask_capable
    }

    async fn listen(&self, _tx: mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        // The gateway WS path does not act as a message source for the
        // channel orchestrator; turns are driven directly by the WS
        // handler loop. Listen is a no-op for this transport.
        Ok(())
    }

    fn supports_free_form_ask(&self) -> bool {
        self.ask_capable
    }

    fn supports_request_answer(&self) -> bool {
        self.ask_capable
    }

    async fn request_answer(
        &self,
        question: &str,
        choices: &[String],
        timeout: Duration,
    ) -> anyhow::Result<AskOutcome> {
        if !self.ask_capable {
            anyhow::bail!("this WebSocket client cannot show questions");
        }
        let request_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.pending_asks.lock().insert(
            request_id.clone(),
            PendingAsk {
                choices: choices.to_vec(),
                tx,
            },
        );
        let _entry = PendingAskEntry {
            asks: &self.pending_asks,
            request_id: &request_id,
        };
        let event = WsChannelEvent::Ask {
            request_id: request_id.clone(),
            question: question.to_string(),
            choices: choices.to_vec(),
            timeout_secs: timeout.as_secs(),
        };
        let reply = async {
            self.event_tx.send(event).await.ok()?;
            tokio::select! {
                biased;
                outcome = rx => outcome.ok(),
                // The socket task ended without draining the registry.
                () = self.event_tx.closed() => None,
            }
        };
        // `?` keeps the `Elapsed` type, which callers report as a timeout.
        tokio::time::timeout(timeout, reply).await?.ok_or_else(|| {
            anyhow::Error::msg(
                "the question was closed before an answer arrived \
                 (client disconnected or turn cancelled)",
            )
        })
    }

    /// Choice questions reach an `ask_user` client through `request_answer`.
    /// This method has no prompt to draw, and the trait default `Ok(None)`
    /// would read to `ask_user` as the user dismissing a question they never
    /// saw, so refuse instead and let the caller fail fast.
    async fn request_choice(
        &self,
        _question: &str,
        _choices: &[String],
        _timeout: Duration,
    ) -> anyhow::Result<Option<String>> {
        anyhow::bail!(NO_CHOICE_PROMPT)
    }

    /// `poll` is not supported here. For a client that takes messages, the
    /// default `Ok(None)` would make `poll` send a text poll and report
    /// success, so refuse like `request_choice`.
    async fn request_multi_choice(
        &self,
        _question: &str,
        _choices: &[String],
        _min_items: usize,
        _max_items: usize,
        _timeout: Duration,
    ) -> anyhow::Result<Option<Vec<String>>> {
        if self.ask_capable {
            anyhow::bail!(NO_CHOICE_PROMPT);
        }
        Ok(None)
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

    async fn request_origin_credential_approval(
        &self,
        recipient: &str,
        request: &ChannelApprovalRequest,
    ) -> bool {
        // This channel is bound to the originating WebSocket and pending map.
        matches!(
            self.request_approval_attributed(recipient, request).await,
            Ok(Some(decision))
                if decision.source == ApprovalSource::Operator
                    && decision.response == ChannelApprovalResponse::Approve
        )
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

        let event = WsChannelEvent::Approval {
            request_id: request_id.clone(),
            tool_name: request.tool_name.clone(),
            arguments_summary: request.arguments_summary.clone(),
            // The approver sees every value before answering. A `tool_call`
            // frame with the args follows only if the call is approved and
            // runs; a denied or timed-out call never sends one.
            arguments: if strict_session_prompt_approval {
                None
            } else {
                request.raw_arguments.as_ref().and_then(display_arguments)
            },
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
    use serde_json::json;
    use std::time::Duration;
    use zeroclaw_api::tool::{Tool, ToolResult};

    /// A channel for a client that did not send the `ask_user` capability.
    fn plain_channel(
        tx: mpsc::Sender<WsChannelEvent>,
        pending: PendingApprovals,
        timeout: Duration,
    ) -> WsApprovalChannel {
        WsApprovalChannel::new(tx, pending, new_pending_asks(), timeout, false)
    }

    #[test]
    fn display_arguments_redacts_secret_keys_at_any_depth_and_keeps_the_rest() {
        let args = serde_json::json!({
            "steps": ["one", "two", "three"],
            "token": "t",
            "headers": {"Authorization": "Bearer x", "accept": "json"},
            "list": [{"client_secret": "s", "name": "n"}],
        });
        let shown = display_arguments(&args).expect("small arguments are shown");
        assert_eq!(shown["steps"], serde_json::json!(["one", "two", "three"]));
        assert_eq!(shown["token"], "[redacted]");
        assert_eq!(shown["headers"]["Authorization"], "[redacted]");
        assert_eq!(shown["headers"]["accept"], "json");
        assert_eq!(shown["list"][0]["client_secret"], "[redacted]");
        assert_eq!(shown["list"][0]["name"], "n");
    }

    #[test]
    fn display_arguments_refuses_oversized_arguments() {
        let args = serde_json::json!({"content": "z".repeat(DISPLAY_ARGUMENTS_MAX_BYTES)});
        assert!(display_arguments(&args).is_none());
    }

    #[test]
    fn serializes_within_counts_the_serialized_bytes() {
        let value = serde_json::json!({"a": "bc"});
        let exact = serde_json::to_vec(&value).expect("serializes").len();
        assert!(serializes_within(&value, exact));
        assert!(!serializes_within(&value, exact - 1));
    }

    #[test]
    fn ws_approval_channel_declines_free_form_ask() {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let pending = new_pending_approvals();
        let channel = plain_channel(tx, pending, Duration::from_secs(30));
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
        let channel = plain_channel(tx, Arc::clone(&pending), Duration::from_secs(30));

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
        let channel: Arc<dyn Channel> = Arc::new(plain_channel(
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

    /// The approver sees every value of the call before answering, with
    /// secret-looking keys redacted at any depth.
    #[tokio::test]
    async fn approval_event_carries_redacted_arguments() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let pending = new_pending_approvals();
        let channel = plain_channel(tx, Arc::clone(&pending), Duration::from_millis(50));
        let steps: Vec<String> = (1..=4)
            .map(|i| format!("step {i}: {}", "x".repeat(90)))
            .collect();
        let request = ChannelApprovalRequest {
            tool_name: "outbound__site_change".to_string(),
            arguments_summary: "steps: [\"step 1…".to_string(),
            raw_arguments: Some(serde_json::json!({
                "steps": steps,
                "auth": {"api_key": "sk-live"},
                "nested": [{"password": "p"}],
            })),
            position: None,
            thread_ts: None,
            strict_session_prompt_approval: false,
        };

        let _ = channel
            .request_approval_attributed("operator", &request)
            .await;
        let Some(WsChannelEvent::Approval { arguments, .. }) = rx.recv().await else {
            panic!("an approval request must reach the client");
        };
        let arguments = arguments.expect("arguments within the cap are attached");
        assert_eq!(arguments["steps"], serde_json::json!(steps));
        assert_eq!(arguments["auth"], "[redacted]");
        assert_eq!(arguments["nested"][0]["password"], "[redacted]");
    }

    #[tokio::test]
    async fn oversized_arguments_fall_back_to_the_summary() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let channel = plain_channel(tx, new_pending_approvals(), Duration::from_millis(50));
        let request = ChannelApprovalRequest {
            tool_name: "file_write".to_string(),
            arguments_summary: "path: a.txt".to_string(),
            raw_arguments: Some(serde_json::json!({
                "path": "a.txt",
                "content": "y".repeat(DISPLAY_ARGUMENTS_MAX_BYTES),
            })),
            position: None,
            thread_ts: None,
            strict_session_prompt_approval: false,
        };

        let _ = channel
            .request_approval_attributed("operator", &request)
            .await;
        let Some(WsChannelEvent::Approval {
            arguments,
            arguments_summary,
            ..
        }) = rx.recv().await
        else {
            panic!("an approval request must reach the client");
        };
        assert!(arguments.is_none());
        assert_eq!(arguments_summary, "path: a.txt");
    }

    #[test]
    fn approval_frame_carries_arguments_only_when_attached() {
        let approvals = new_pending_approvals();
        let event = |arguments| WsChannelEvent::Approval {
            request_id: "r1".to_string(),
            tool_name: "file_write".to_string(),
            arguments_summary: "path: a".to_string(),
            arguments,
            timeout_secs: 30,
        };
        let with = event(Some(json!({"path": "a"}))).frame(&approvals);
        assert_eq!(with["type"], "approval_request");
        assert_eq!(with["arguments"]["path"], "a");
        assert!(event(None).frame(&approvals).get("arguments").is_none());
    }

    fn approval_request() -> ChannelApprovalRequest {
        ChannelApprovalRequest {
            tool_name: "file_write".to_string(),
            arguments_summary: "path=a.txt".to_string(),
            raw_arguments: None,
            position: None,
            thread_ts: None,
            strict_session_prompt_approval: false,
        }
    }

    #[tokio::test]
    async fn origin_credential_approval_accepts_only_one_time_approval() {
        for (decision, expected) in [
            (ChannelApprovalResponse::Approve, true),
            (ChannelApprovalResponse::AlwaysApprove, false),
            (ChannelApprovalResponse::Deny, false),
        ] {
            let (tx, mut rx) = mpsc::channel(8);
            let pending = new_pending_approvals();
            let channel = plain_channel(tx, Arc::clone(&pending), Duration::from_secs(1));
            let request = approval_request();
            let respond = async {
                let Some(WsChannelEvent::Approval { request_id, .. }) = rx.recv().await else {
                    panic!("expected an approval prompt on the originating WebSocket");
                };
                pending
                    .lock()
                    .remove(&request_id)
                    .unwrap()
                    .sender
                    .send(decision)
                    .unwrap();
            };
            let (approved, ()) = tokio::join!(
                channel.request_origin_credential_approval("operator", &request),
                respond
            );
            assert_eq!(approved, expected);
            assert!(pending.lock().is_empty());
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

        let frame = |request_id: &str| {
            WsChannelEvent::Approval {
                request_id: request_id.to_string(),
                tool_name: "session_prompt_set".to_string(),
                arguments_summary: "Set session prompt".to_string(),
                arguments: None,
                timeout_secs: 30,
            }
            .frame(&pending)
        };
        assert_eq!(frame("strict")["allow_always"], false);
        assert_eq!(frame("ordinary")["allow_always"], true);
        assert_eq!(frame("missing")["allow_always"], false);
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
        let channel = plain_channel(tx, pending, Duration::from_millis(50));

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
        let channel = plain_channel(tx, Arc::clone(&pending), Duration::from_secs(30));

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
        let channel = plain_channel(tx, pending, Duration::from_millis(50));

        let response = channel
            .request_approval("operator", &approval_request())
            .await
            .expect("timeout is not an error");
        assert_eq!(response, Some(ChannelApprovalResponse::Deny));
    }

    type Events = mpsc::Receiver<WsChannelEvent>;

    fn channel_with(ask_capable: bool) -> (Arc<WsApprovalChannel>, Events, PendingAsks) {
        let (tx, rx) = mpsc::channel(8);
        let asks = new_pending_asks();
        let channel = Arc::new(WsApprovalChannel::new(
            tx,
            new_pending_approvals(),
            Arc::clone(&asks),
            Duration::from_secs(30),
            ask_capable,
        ));
        (channel, rx, asks)
    }

    /// A channel map holding `channel` under the gateway's `wss` key.
    fn wss_map(channel: Arc<WsApprovalChannel>) -> zeroclaw_tools::ask_user::ChannelMapHandle {
        Arc::new(parking_lot::RwLock::new(HashMap::from([(
            "wss".to_string(),
            channel as Arc<dyn Channel>,
        )])))
    }

    fn ask_tool(
        channel: Arc<WsApprovalChannel>,
        args: serde_json::Value,
    ) -> tokio::task::JoinHandle<ToolResult> {
        let tool = zeroclaw_tools::ask_user::AskUserTool::new(
            Arc::new(zeroclaw_config::policy::SecurityPolicy::default()),
            wss_map(channel),
        );
        zeroclaw_spawn::spawn!(async move { tool.execute(args).await.expect("ask_user runs") })
    }

    /// The next question the channel hands to the socket loop.
    async fn next_ask(events: &mut Events) -> serde_json::Value {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("a question is emitted")
            .expect("the channel is alive");
        let frame = event.frame(&new_pending_approvals());
        assert_eq!(frame["type"], "ask_request");
        frame
    }

    fn answer(asks: &PendingAsks, frame: &serde_json::Value, answer: &str) -> AskResolution {
        resolve_ask_response(
            asks,
            &json!({"request_id": frame["request_id"], "answer": answer}),
        )
    }

    #[tokio::test]
    async fn without_the_capability_nothing_changes() {
        let (channel, mut events, asks) = channel_with(false);

        assert!(!channel.supports_free_form_ask());
        assert!(!channel.supports_outbound_send());
        assert!(!channel.supports_request_answer());
        channel
            .send(&SendMessage::new("hello", ""))
            .await
            .expect("send stays a no-op success");
        channel
            .request_choice("Pick", &["A".to_string()], Duration::from_secs(1))
            .await
            .expect_err("choice questions are still refused");
        assert_eq!(
            channel
                .request_multi_choice("Pick", &["A".to_string()], 1, 1, Duration::from_secs(1))
                .await
                .expect("the default multi-choice answer"),
            None
        );
        channel
            .request_answer("Name?", &[], Duration::from_secs(1))
            .await
            .expect_err("no question can be shown");
        assert!(events.try_recv().is_err(), "nothing may reach the client");
        assert!(asks.lock().is_empty());
    }

    #[tokio::test]
    async fn without_the_capability_the_tools_fail_as_before() {
        let (channel, mut events, _asks) = channel_with(false);

        let free_form = ask_tool(Arc::clone(&channel), json!({"question": "Name?"}))
            .await
            .expect("tool task");
        assert!(!free_form.success);
        assert!(
            free_form
                .error
                .unwrap_or_default()
                .contains("requires `choices`")
        );

        let escalate = zeroclaw_tools::escalate::EscalateToHumanTool::new(
            Arc::new(zeroclaw_config::policy::SecurityPolicy::default()),
            vec![],
            wss_map(channel),
        );
        for wait in [false, true] {
            let result = escalate
                .execute(json!({"summary": "Help", "wait_for_response": wait}))
                .await
                .expect("escalate runs");
            assert!(!result.success);
            assert!(
                result
                    .error
                    .unwrap_or_default()
                    .contains("cannot deliver an escalation message")
            );
        }
        assert!(events.try_recv().is_err(), "nothing may reach the client");
    }

    #[tokio::test]
    async fn poll_fails_with_and_without_the_capability_and_sends_nothing() {
        for ask_capable in [false, true] {
            for multi_select in [false, true] {
                let (channel, mut events, asks) = channel_with(ask_capable);
                let poll = zeroclaw_tools::poll::PollTool::new(
                    Arc::new(zeroclaw_config::policy::SecurityPolicy::default()),
                    wss_map(channel),
                );

                let result = tokio::time::timeout(
                    Duration::from_secs(5),
                    poll.execute(json!({
                        "question": "Lunch?",
                        "options": ["Soup", "Salad"],
                        "multi_select": multi_select,
                    })),
                )
                .await
                .expect("poll returns at once")
                .expect("poll runs");

                let case = format!("capable={ask_capable} multi={multi_select}");
                assert!(!result.success, "{case}");
                assert!(events.try_recv().is_err(), "{case}: nothing may be sent");
                assert!(asks.lock().is_empty(), "{case}");
            }
        }
    }

    #[tokio::test]
    async fn the_capability_turns_on_asking_and_sending() {
        let (channel, _events, _asks) = channel_with(true);
        assert!(channel.supports_free_form_ask());
        assert!(channel.supports_outbound_send());
        assert!(channel.supports_request_answer());
    }

    #[tokio::test]
    async fn choice_and_free_form_answers_reach_the_tool_result() {
        for (args, choices, reply) in [
            (
                json!({"question": "Continue?", "choices": ["Yes", "No"], "timeout_secs": 42}),
                json!(["Yes", "No"]),
                "No",
            ),
            (
                json!({"question": "Continue?", "timeout_secs": 42}),
                json!([]),
                "after lunch",
            ),
        ] {
            let (channel, mut events, asks) = channel_with(true);
            let tool = ask_tool(channel, args);

            let frame = next_ask(&mut events).await;
            assert_eq!(frame["question"], "Continue?");
            assert_eq!(frame["choices"], choices);
            assert_eq!(frame["timeout_secs"], 42);
            assert_eq!(answer(&asks, &frame, reply), AskResolution::Resolved);

            let result = tool.await.expect("tool task");
            assert!(result.success, "error: {:?}", result.error);
            assert_eq!(result.output, reply);
            assert!(asks.lock().is_empty());
        }
    }

    #[tokio::test]
    async fn a_dismissed_question_is_a_successful_result() {
        let (channel, mut events, asks) = channel_with(true);
        let tool = ask_tool(channel, json!({"question": "Continue?"}));

        let frame = next_ask(&mut events).await;
        assert_eq!(
            resolve_ask_response(
                &asks,
                &json!({"request_id": frame["request_id"], "dismissed": true}),
            ),
            AskResolution::Resolved
        );

        let result = tool.await.expect("tool task");
        assert!(result.success, "error: {:?}", result.error);
        assert_eq!(
            result.output,
            "DISMISSED: the question was closed without a choice."
        );
    }

    #[tokio::test]
    async fn invalid_responses_leave_the_question_pending() {
        let (channel, mut events, asks) = channel_with(true);
        let tool = ask_tool(
            channel,
            json!({"question": "Continue?", "choices": ["Yes", "No"]}),
        );
        let frame = next_ask(&mut events).await;
        let id = &frame["request_id"];

        for invalid in [
            json!({"answer": "Yes"}),
            json!({"request_id": "", "answer": "Yes"}),
            json!({"request_id": id}),
            json!({"request_id": id, "dismissed": false}),
            json!({"request_id": id, "dismissed": "true"}),
            json!({"request_id": id, "answer": "Yes", "dismissed": true}),
            json!({"request_id": id, "answer": ""}),
            json!({"request_id": id, "answer": 1}),
            json!({"request_id": id, "answer": "yes"}),
            json!({"request_id": id, "answer": "Maybe"}),
        ] {
            assert_eq!(
                resolve_ask_response(&asks, &invalid),
                AskResolution::Invalid,
                "{invalid}"
            );
            assert_eq!(asks.lock().len(), 1, "still pending after {invalid}");
        }
        assert_eq!(
            resolve_ask_response(&asks, &json!({"request_id": "other", "answer": "Yes"})),
            AskResolution::Unknown
        );

        assert_eq!(answer(&asks, &frame, "Yes"), AskResolution::Resolved);
        assert_eq!(tool.await.expect("tool task").output, "Yes");
        assert_eq!(
            answer(&asks, &frame, "Yes"),
            AskResolution::Unknown,
            "an answered question is gone"
        );
    }

    #[tokio::test]
    async fn concurrent_questions_resolve_by_their_own_request_id() {
        let (channel, mut events, asks) = channel_with(true);
        let first = ask_tool(Arc::clone(&channel), json!({"question": "first"}));
        let second = ask_tool(channel, json!({"question": "second"}));

        let mut frames = [next_ask(&mut events).await, next_ask(&mut events).await];
        frames.sort_by_key(|frame| frame["question"].as_str().map(str::to_string));
        assert_ne!(frames[0]["request_id"], frames[1]["request_id"]);

        // Answered in the opposite order.
        assert_eq!(answer(&asks, &frames[1], "two"), AskResolution::Resolved);
        assert_eq!(answer(&asks, &frames[0], "one"), AskResolution::Resolved);

        assert_eq!(first.await.expect("tool task").output, "one");
        assert_eq!(second.await.expect("tool task").output, "two");
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_question_times_out_and_is_removed() {
        let (channel, _events, asks) = channel_with(true);

        let error = channel
            .request_answer("Name?", &[], Duration::from_secs(5))
            .await
            .expect_err("nobody answers");

        assert!(error.is::<tokio::time::error::Elapsed>(), "{error}");
        assert!(asks.lock().is_empty());
    }

    #[tokio::test]
    async fn a_question_fails_at_once_when_the_client_is_gone() {
        // The socket task ended: its receiver is dropped.
        let (channel, events, asks) = channel_with(true);
        let call = ask_tool(channel, json!({"question": "Name?"}));
        drop(events);
        let result = call.await.expect("tool task");
        assert!(!result.success);
        assert_ne!(result.output, "TIMEOUT");
        assert!(result.error.unwrap_or_default().contains("disconnected"));
        assert!(asks.lock().is_empty());

        // The socket loop drains the registry while it stays alive.
        let (channel, mut events, asks) = channel_with(true);
        let call = ask_tool(channel, json!({"question": "Name?"}));
        next_ask(&mut events).await;
        asks.lock().clear();
        let result = call.await.expect("tool task");
        assert!(!result.success);
        assert!(result.error.unwrap_or_default().contains("disconnected"));
    }

    #[tokio::test]
    async fn a_dropped_question_future_removes_its_entry() {
        let (channel, mut events, asks) = channel_with(true);
        let call = ask_tool(channel, json!({"question": "Name?"}));
        next_ask(&mut events).await;
        assert_eq!(asks.lock().len(), 1);

        call.abort();
        assert!(call.await.expect_err("aborted").is_cancelled());

        assert!(asks.lock().is_empty());
    }

    fn send_in_background(
        channel: Arc<WsApprovalChannel>,
    ) -> tokio::task::JoinHandle<anyhow::Result<()>> {
        zeroclaw_spawn::spawn!(async move { channel.send(&SendMessage::new("hello", "")).await })
    }

    #[tokio::test]
    async fn send_succeeds_only_after_the_frame_was_written() {
        let (channel, mut events, _asks) = channel_with(true);
        let call = send_in_background(channel);

        let event = events.recv().await.expect("a message is emitted");
        assert_eq!(
            event.frame(&new_pending_approvals()),
            json!({"type": "channel_message", "content": "hello"})
        );
        tokio::task::yield_now().await;
        assert!(!call.is_finished(), "send waits for the write");

        event.delivered();
        call.await.expect("send task").expect("written");
    }

    #[tokio::test]
    async fn send_fails_when_the_viewer_is_gone() {
        // The socket loop discards the event.
        let (channel, mut events, asks) = channel_with(true);
        let call = send_in_background(channel);
        let event = events.recv().await.expect("a message is emitted");
        event.discard(&new_pending_approvals(), &asks);
        call.await.expect("send task").expect_err("not delivered");

        // The socket task already ended.
        let (channel, events, _asks) = channel_with(true);
        drop(events);
        channel
            .send(&SendMessage::new("hello", ""))
            .await
            .expect_err("not delivered");
    }

    #[tokio::test(start_paused = true)]
    async fn send_fails_when_the_write_is_not_confirmed_in_time() {
        let (channel, _events, _asks) = channel_with(true);

        let error = channel
            .send(&SendMessage::new("hello", ""))
            .await
            .expect_err("nobody writes the frame");

        assert!(error.to_string().contains("10 seconds"), "{error}");
    }

    #[tokio::test]
    async fn discarding_a_question_fails_it_and_approvals_keep_their_shape() {
        let (tx, mut events) = mpsc::channel(8);
        let approvals = new_pending_approvals();
        let asks = new_pending_asks();
        let channel = Arc::new(WsApprovalChannel::new(
            tx,
            Arc::clone(&approvals),
            Arc::clone(&asks),
            Duration::from_secs(30),
            true,
        ));

        let call = ask_tool(Arc::clone(&channel), json!({"question": "Name?"}));
        let event = events.recv().await.expect("a question is emitted");
        event.discard(&approvals, &asks);
        assert!(!call.await.expect("tool task").success);

        let call = zeroclaw_spawn::spawn!(async move {
            channel
                .request_approval("operator", &approval_request())
                .await
        });
        let event = events.recv().await.expect("a prompt is emitted");
        let frame = event.frame(&approvals);
        assert_eq!(
            frame,
            json!({
                "type": "approval_request",
                "request_id": frame["request_id"],
                "tool": "file_write",
                "arguments_summary": "path=a.txt",
                "timeout_secs": 30,
                "allow_always": true,
            })
        );
        event.discard(&approvals, &asks);
        assert_eq!(
            call.await.expect("approval task").expect("not an error"),
            Some(ChannelApprovalResponse::Deny)
        );
    }
}
