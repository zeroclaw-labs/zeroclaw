//! The dashboard chat socket, `GET /ws/chat`, for a signed-in dashboard
//! session, served through the core. The gateway translates the chat frame
//! protocol to the core's session methods and their `session/update` stream,
//! on the socket's own core connection. Each socket is one conversation,
//! created when it opens and closed when it closes ([`CoreChat`]). The core
//! runs every turn, keeps the conversation under the signed-in principal and
//! applies that principal's grants; the gateway holds nothing beyond the
//! socket.
//!
//! What the core does not offer this socket is refused with a frame that
//! says so, never approximated: steering a running turn, and SOP approvals,
//! whose decision the core would record under the wrong approver. A failed
//! turn is reported without its details, which stay in the core's log.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};
use zeroclaw_api::jsonrpc::error_codes::AUTH_REQUIRED;
use zeroclaw_config::schema::AliasedAgentConfig;
use zeroclaw_rpc_client::{ClientError, Method, Notification, RpcClient};
use zeroclaw_rpc_proto::MAX_FRAME_BYTES;
use zeroclaw_rpc_proto::notification::SESSION_UPDATE;
use zeroclaw_rpc_proto::types::{SessionUpdateEvent, TurnCompletionOutcome, TurnUsageTotals};

use crate::AppState;
use crate::dashboard_core::{
    CoreCaller, CoreChat, CoreFailure, Sent, agent_not_allowed, chat_not_permitted,
    not_dispatchable_message,
};
use crate::dashboard_session::{
    DashboardAuth, SessionWatch, WS_CLOSE_GOING_AWAY, WS_CLOSE_SESSION_ENDED, session_known_lost,
    session_lost,
};
use crate::ws::{
    ConnectParams, ContextDisplay, WS_PROTOCOL, WsQuery, close_for_reconnect, close_with,
    gateway_stop_signal, history_trimmed_ws_frame, tick_websocket_ping, websocket_ping_interval,
};

/// The longest the gateway waits for a turn's answer. The core's own limits
/// end a turn long before this.
const TURN_CEILING: Duration = Duration::from_secs(24 * 60 * 60);

/// Close reason for a socket whose dashboard session ended or lost access.
const SESSION_ENDED_REASON: &str = "dashboard session ended";

/// WebSocket close code after a `CONVERSATION_LIMIT` error frame: the
/// session already has as many chats open as it may, so no conversation was
/// created. A browser never learns why an upgrade was refused, so this is
/// said on an accepted socket.
pub(crate) const WS_CLOSE_CONVERSATION_LIMIT: u16 = 4409;

/// WebSocket close code after a `CONVERSATION_CLOSED` error frame: the
/// conversation was closed under the socket, by the core or an operator. A
/// new socket starts a new one.
pub(crate) const WS_CLOSE_CONVERSATION_CLOSED: u16 = 4410;

const CONVERSATION_CLOSED_MESSAGE: &str = "This conversation was closed; start a new one";

type Receiver = SplitStream<WebSocket>;

/// How long one frame may wait on a browser that stopped reading before the
/// socket counts as gone.
pub(crate) const WRITE_DEADLINE: Duration = Duration::from_secs(10);

/// The socket's sending half. Every write gives up when the session ends,
/// when the gateway generation stops, or when a browser that stopped reading
/// holds it past [`WRITE_DEADLINE`], so a chat stuck on a write still reaches
/// its close.
struct Sender {
    sink: SplitSink<WebSocket, Message>,
    ended: tokio_util::sync::CancellationToken,
    stopping: watch::Receiver<bool>,
}

impl Sender {
    fn new(
        sink: SplitSink<WebSocket, Message>,
        ended: tokio_util::sync::CancellationToken,
        state: &AppState,
    ) -> Self {
        Self {
            sink,
            ended,
            stopping: state.shutdown_tx.subscribe(),
        }
    }

    async fn write(&mut self, message: Message) -> Result<(), axum::Error> {
        let mut stopping = self.stopping.clone();
        let ended = &self.ended;
        let lost = async move {
            if *stopping.borrow() || stopping.has_changed().is_err() {
                return;
            }
            tokio::select! {
                () = ended.cancelled() => {}
                _ = stopping.changed() => {}
            }
        };
        tokio::select! {
            biased;
            () = lost => Err(axum::Error::new("the chat ended")),
            sent = tokio::time::timeout(WRITE_DEADLINE, self.sink.send(message)) => {
                sent.unwrap_or_else(|_| Err(axum::Error::new("the browser stopped reading")))
            }
        }
    }
}

/// Open the chat socket, with a conversation of its own on the core. The
/// agent is checked and the conversation created before the upgrade, so a
/// refusal is answered over HTTP, as on the in-process chat.
pub(crate) async fn ws_chat_through_core(
    caller: CoreCaller,
    state: AppState,
    params: WsQuery,
    headers: &HeaderMap,
    ws: WebSocketUpgrade,
    dashboard: Option<Arc<DashboardAuth>>,
) -> Response {
    let Some(agent_alias) = params.agent_alias.filter(|s| !s.trim().is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            "Missing required `agent` query parameter — pass `?agent=<alias>` matching a configured [agents.<alias>] entry.",
        )
            .into_response();
    };
    // Checked before the core sees the alias: an agent this account may not
    // use is refused without saying whether it exists.
    if !caller.session.grants.may_use_agent(&agent_alias) {
        return agent_not_allowed();
    }
    if !crate::dashboard_core::may_chat(&caller.session.grants) {
        return chat_not_permitted();
    }
    if state.config.read().agent(&agent_alias).is_none() {
        return (
            StatusCode::BAD_REQUEST,
            format!("Unknown agent `{agent_alias}` — no [agents.{agent_alias}] entry configured."),
        )
            .into_response();
    }
    // Read live, as again once the chat's connection is verified and before
    // each prompt: an agent that is disabled, or lacks what a turn runs on,
    // takes no new conversation.
    if !agent_takes_turns(&state, &agent_alias) {
        return agent_not_dispatchable(&agent_alias);
    }
    // The socket closes once the session ends, or stops granting what was
    // just checked: the chat's session grants and its agent.
    let watch = dashboard.map(|auth| {
        SessionWatch::for_chat(auth, Arc::clone(&caller.session), &agent_alias, &state)
    });
    // Every socket starts a conversation of its own: a dashboard id in the
    // URL names nothing here.
    let cwd = params.cwd.or(params.workspace_dir);
    let requests_protocol = headers
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|protos| protos.split(',').any(|p| p.trim() == WS_PROTOCOL));
    let ws = if requests_protocol {
        ws.protocols([WS_PROTOCOL])
    } else {
        ws
    };
    // Bound both a single frame and fragmented-message assembly before
    // parsing or copying the prompt. RpcClient checks the final encoded RPC
    // envelope separately, including escaping and the terminating newline.
    let ws = ws
        .max_frame_size(MAX_FRAME_BYTES as usize)
        .max_message_size(MAX_FRAME_BYTES as usize);
    let mut core = match caller
        .open_chat(&agent_alias, cwd.as_deref(), || {
            agent_takes_turns(&state, &agent_alias)
        })
        .await
    {
        Ok(core) => core,
        // Said on the socket: the browser would see only a dropped one.
        Err(CoreFailure::ConversationLimit) => {
            let ended = caller.session.ended.clone();
            return ws
                .on_upgrade(move |socket| async move {
                    let (sink, mut receiver) = socket.split();
                    let mut sender = Sender::new(sink, ended, &state);
                    if let Some(stop) =
                        turn_failed(&mut sender, CoreFailure::ConversationLimit).await
                    {
                        finish(&mut sender, &mut receiver, stop).await;
                    }
                })
                .into_response();
        }
        Err(failure) => return failure.into_response(),
    };
    let name = params
        .name
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty());
    if let Some(name) = &name {
        // A name is cosmetic: a refusal does not stop the chat.
        let session_id = core.core_id.clone();
        let _ = core
            .call::<Value>(
                Method::SessionRename,
                json!({ "session_id": session_id, "title": name }),
            )
            .await;
    }
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Connect).with_attrs(
            ::serde_json::json!({
                "principal_id": caller.session.principal().id.as_str(),
                "admin": caller.session.is_admin(),
                "agent": agent_alias,
            })
        ),
        "dashboard chat opened through the core"
    );
    let chat = Chat { core, state, watch };
    // A socket that never upgrades drops the chat, which closes its
    // conversation.
    ws.on_upgrade(move |socket| chat.run(socket, name))
        .into_response()
}

/// How a socket ends.
#[derive(Debug)]
pub(crate) enum Stop {
    /// The peer left, or the socket was already closed.
    Gone,
    /// Close with this code; the client must not reconnect on its own.
    Close(u16),
    /// The gateway generation is stopping: close so the client reconnects.
    Reconnect,
}

/// Take a queued update without waiting for another, while keeping the
/// session check ahead of output even when every receive is ready.
pub(crate) async fn next_queued_update(
    watch: &mut Option<SessionWatch>,
    state: &AppState,
    stopping: &mut watch::Receiver<bool>,
    updates: &mut broadcast::Receiver<Notification>,
) -> Result<Result<Notification, broadcast::error::TryRecvError>, Stop> {
    tokio::select! {
        biased;
        code = session_lost(watch, state) => Err(Stop::Close(code)),
        _ = gateway_stop_signal(stopping) => Err(Stop::Reconnect),
        update = async { updates.try_recv() } => Ok(update),
    }
}

/// How a turn ended, for the socket.
enum TurnEnd {
    /// The socket stays open for the next message.
    Finished,
    Stop(Stop),
    /// The core asked for a new handshake before the turn ran.
    AuthRequired,
}

struct Chat {
    /// The socket's conversation, on its own connection.
    core: CoreChat,
    state: AppState,
    watch: Option<SessionWatch>,
}

impl Chat {
    /// Serve the socket, then close its conversation: it ends with the
    /// socket.
    async fn run(mut self, socket: WebSocket, name: Option<String>) {
        let (sink, mut receiver) = socket.split();
        let mut sender = Sender::new(sink, self.core.ended(), &self.state);
        let stop = self.serve(&mut sender, &mut receiver, name).await;
        let Chat { core, .. } = self;
        // The conversation closes while the browser is told, not after it
        // answers: a browser that never answers the close holds up neither.
        tokio::join!(core.close(), finish(&mut sender, &mut receiver, stop));
    }

    /// Serve the socket until it ends, and say how.
    async fn serve(
        &mut self,
        sender: &mut Sender,
        receiver: &mut Receiver,
        name: Option<String>,
    ) -> Stop {
        let mut start = json!({
            "type": "session_start",
            "session_id": self.core.core_id,
            "resumed": false,
            "message_count": 0,
        });
        if let Some(name) = name {
            start["name"] = Value::String(name);
        }
        if send(sender, &start).await.is_err() {
            return Stop::Gone;
        }
        let mut ping = websocket_ping_interval(&self.state.config.read());
        let mut stopping = self.state.shutdown_tx.subscribe();

        // The first frame may be a `connect` handshake; anything else is the
        // first message. The session is polled before the socket, as between
        // turns, so a client that keeps frames ready cannot hold off the
        // recheck that sees a lost grant.
        let mut first_message = None;
        loop {
            let frame = tokio::select! {
                biased;
                code = session_lost(&mut self.watch, &self.state) => return Stop::Close(code),
                _ = gateway_stop_signal(&mut stopping) => return Stop::Reconnect,
                frame = receiver.next() => frame,
                _ = tick_websocket_ping(&mut ping) => {
                    if sender.write(Message::Ping(Vec::new().into())).await.is_err() {
                        return Stop::Gone;
                    }
                    continue;
                }
            };
            match frame {
                Some(Ok(Message::Text(text))) => {
                    match serde_json::from_str::<ConnectParams>(&text) {
                        Ok(connect) if connect.msg_type == "connect" => {
                            // The conversation was bound to its working
                            // directory when it was opened, before this frame
                            // could arrive.
                            if connect.cwd.is_some() && connect.cwd.as_deref() != self.core.cwd() {
                                let error = json!({
                                    "type": "error",
                                    "message": "this chat fixes the session's working directory when the socket opens: pass `cwd` in the URL",
                                    "code": "INVALID_CWD",
                                });
                                let _ = send(sender, &error).await;
                                return Stop::Gone;
                            }
                            let ack = json!({
                                "type": "connected",
                                "message": "Connection established",
                            });
                            if send(sender, &ack).await.is_err() {
                                return Stop::Gone;
                            }
                        }
                        _ => first_message = Some(text.to_string()),
                    }
                    break;
                }
                Some(Ok(Message::Ping(payload))) => {
                    if sender.write(Message::Pong(payload)).await.is_err() {
                        return Stop::Gone;
                    }
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return Stop::Gone,
                // Binary and Pong frames are ignored here, but each counts
                // against the task's budget, so a stream of them still lets
                // the session's recheck run.
                Some(Ok(_)) => tokio::task::coop::consume_budget().await,
            }
        }

        if let Some(text) = first_message {
            let stop = self
                .on_frame(sender, receiver, &mut ping, &mut stopping, &text)
                .await;
            if let Some(stop) = stop {
                return stop;
            }
        }

        loop {
            let frame = tokio::select! {
                biased;
                _ = gateway_stop_signal(&mut stopping) => return Stop::Reconnect,
                code = session_lost(&mut self.watch, &self.state) => return Stop::Close(code),
                frame = receiver.next() => frame,
                _ = tick_websocket_ping(&mut ping) => {
                    if sender.write(Message::Ping(Vec::new().into())).await.is_err() {
                        return Stop::Gone;
                    }
                    continue;
                }
            };
            let text = match frame {
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Ping(payload))) => {
                    if sender.write(Message::Pong(payload)).await.is_err() {
                        return Stop::Gone;
                    }
                    continue;
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return Stop::Gone,
                // Ignored, but charged to the task's budget as before the
                // first frame, so the session's recheck still runs.
                Some(Ok(_)) => {
                    tokio::task::coop::consume_budget().await;
                    continue;
                }
            };
            let stop = self
                .on_frame(sender, receiver, &mut ping, &mut stopping, &text)
                .await;
            if let Some(stop) = stop {
                return stop;
            }
        }
    }

    /// Answer one client frame between turns. `Some` ends the socket.
    async fn on_frame(
        &mut self,
        sender: &mut Sender,
        receiver: &mut Receiver,
        ping: &mut Option<tokio::time::Interval>,
        stopping: &mut watch::Receiver<bool>,
        text: &str,
    ) -> Option<Stop> {
        // Between turns, every frame is checked against the session as a
        // request would be, before anything is done with it: a session that
        // ended, or no longer grants the chat's session verbs or its agent, is
        // seen here, not at the next periodic recheck.
        if let Err(code) =
            crate::dashboard_session::session_admits_now(&mut self.watch, &self.state).await
        {
            return Some(Stop::Close(code));
        }
        let parsed: Value = match serde_json::from_str(text) {
            Ok(parsed) => parsed,
            Err(e) => {
                let error = json!({
                    "type": "error",
                    "message": format!("Invalid JSON: {e}"),
                    "code": "INVALID_JSON",
                });
                return refusal(sender, &error).await;
            }
        };
        match parsed["type"].as_str().unwrap_or("") {
            crate::api_codex_usage::REQUEST => {
                // A scoped chat grant never grants access to the shared subscription.
                match crate::api_codex_usage::request_id(&parsed) {
                    Some(id) => {
                        refusal(
                            sender,
                            &crate::api_codex_usage::unavailable(id, "not_permitted"),
                        )
                        .await
                    }
                    None => None,
                }
            }
            "approval_response" => {
                if is_sop_approval(&parsed) {
                    return refusal(sender, &sop_approval_refusal()).await;
                }
                let Some((request_id, decision)) = approval_decision(&parsed) else {
                    let error = json!({
                        "type": "error",
                        "message": "approval_response requires request_id and decision in {approve,deny,always}",
                        "code": "INVALID_APPROVAL_RESPONSE",
                    });
                    return refusal(sender, &error).await;
                };
                match self.approve(request_id, decision).await {
                    Ok(result) if result.acknowledged => None,
                    Ok(result) => {
                        refusal(
                            sender,
                            &unacknowledged_approval(result.retryable == Some(true)),
                        )
                        .await
                    }
                    Err(code) => Some(Stop::Close(code)),
                }
            }
            "message" => {
                let content = parsed["content"].as_str().unwrap_or("");
                if content.is_empty() {
                    let error = json!({
                        "type": "error",
                        "message": "Message content cannot be empty",
                        "code": "EMPTY_CONTENT",
                    });
                    return refusal(sender, &error).await;
                }
                // The core's session methods carry no breadcrumb context, so
                // the field is refused rather than silently dropped. Absent,
                // null or blank means "no context", as on the operator socket.
                let blank = |value: &Value| value.as_str().is_some_and(|t| t.trim().is_empty());
                if !parsed["trim_context"].is_null() && !blank(&parsed["trim_context"]) {
                    let error = json!({
                        "type": "error",
                        "message": "trim_context is not available on a signed-in dashboard chat",
                        "code": "TRIM_CONTEXT_UNSUPPORTED",
                    });
                    return refusal(sender, &error).await;
                }
                self.turn(sender, receiver, ping, stopping, content).await
            }
            other => {
                let error = json!({
                    "type": "error",
                    "message": format!(
                        "Unsupported message type \"{other}\". Send {{\"type\":\"message\",\"content\":\"your text\"}}"
                    ),
                    "code": "UNKNOWN_MESSAGE_TYPE",
                });
                refusal(sender, &error).await
            }
        }
    }

    /// Run one turn. A connection whose binding lapsed before the turn ran
    /// is replaced once, and the conversation rebound on the new one.
    ///
    /// A renewal can wait on the identity provider, and the core takes a
    /// prompt without `sessions:read` or `sessions:update`. So after a
    /// renewal the session is checked again, as [`Self::on_frame`] checks
    /// it, before the rebind and before the prompt. A session that no longer
    /// admits the chat closes it, and no prompt is sent.
    async fn turn(
        &mut self,
        sender: &mut Sender,
        receiver: &mut Receiver,
        ping: &mut Option<tokio::time::Interval>,
        stopping: &mut watch::Receiver<bool>,
        content: &str,
    ) -> Option<Stop> {
        let mut renewed = false;
        // The session was checked as the frame arrived, after every renewal
        // so far.
        let mut checked = self.core.renewals();
        loop {
            if let Err(code) = self.admits_after_renewal(&mut checked).await {
                return Some(Stop::Close(code));
            }
            // A new handshake may have replaced the chat's connection since
            // the conversation was bound; rebind it there first, so its
            // approval requests reach this socket. The rebind renews a
            // connection that dropped, or whose binding lapsed.
            match self.core.rebind().await {
                Ok(()) => {}
                Err(CoreFailure::NotFound) => return conversation_closed(sender).await,
                Err(failure) => return turn_failed(sender, failure).await,
            }
            if let Err(code) = self.admits_after_renewal(&mut checked).await {
                return Some(Stop::Close(code));
            }
            match self
                .relay_turn(sender, receiver, ping, stopping, content)
                .await
            {
                TurnEnd::Finished => return None,
                TurnEnd::Stop(stop) => return Some(stop),
                TurnEnd::AuthRequired if !renewed => {
                    renewed = true;
                    if let Err(failure) = self.core.renew().await {
                        return turn_failed(sender, failure).await;
                    }
                }
                TurnEnd::AuthRequired => {
                    self.core.end_session();
                    return turn_failed(sender, CoreFailure::SessionEnded).await;
                }
            }
        }
    }

    /// Check the session again if the chat's connection was renewed since
    /// `checked`, the renewals it was last checked after. `Err` carries the
    /// close code when it no longer admits the chat.
    async fn admits_after_renewal(&mut self, checked: &mut u64) -> Result<(), u16> {
        let renewals = self.core.renewals();
        if renewals != *checked {
            crate::dashboard_session::session_admits_now(&mut self.watch, &self.state).await?;
            *checked = renewals;
        }
        Ok(())
    }

    /// Prompt the core and relay the turn to the socket.
    ///
    /// A client that leaves mid-turn, or whose session ends, ends the chat
    /// there: the approvals it was shown are refused, and the close that
    /// follows cancels the turn.
    async fn relay_turn(
        &mut self,
        sender: &mut Sender,
        receiver: &mut Receiver,
        ping: &mut Option<tokio::time::Interval>,
        stopping: &mut watch::Receiver<bool>,
        content: &str,
    ) -> TurnEnd {
        // The session may have ended while the turn waited for its
        // connection, and a sign-out does not stop the token the chat keeps
        // for its handshakes. Nothing is awaited from here to the prompt's
        // first poll, so a session already known to be over sends no prompt.
        if let Some(code) = session_known_lost(&mut self.watch) {
            return TurnEnd::Stop(Stop::Close(code));
        }
        // The agent too, by the live config: one disabled since the chat
        // opened gets no prompt, and the chat stays open for when it is
        // enabled again.
        let agent = self.core.agent_alias();
        if !agent_takes_turns(&self.state, agent) {
            let error = json!({
                "type": "error",
                "message": not_dispatchable_message(agent),
                "code": "AGENT_NOT_DISPATCHABLE",
            });
            return match refusal(sender, &error).await {
                Some(stop) => TurnEnd::Stop(stop),
                None => TurnEnd::Finished,
            };
        }
        let client = self.core.bound();
        let session_id = self.core.core_id.clone();
        // A fresh receiver sees only what follows this turn's prompt, and the
        // turn's identity tells its end apart from another viewer's turn on
        // the same conversation.
        let mut updates = client.notifications();
        let generation = uuid::Uuid::new_v4().as_u64_pair().0;
        let prompt = client.request_with_timeout(
            Method::SessionPrompt.wire_name(),
            json!({
                "session_id": session_id,
                "prompt": content,
                "client_turn_generation": generation,
            }),
            TURN_CEILING,
        );
        tokio::pin!(prompt);
        let mut turn = TurnRelay {
            client: Arc::clone(&client),
            session_id: session_id.clone(),
            generation,
            client_gone: false,
            relayed_any: false,
            stop: None,
            meter: ContextMeter::default(),
            approval_receipts: BTreeMap::new(),
        };

        loop {
            // The chat ends with its browser or its session, mid-turn too:
            // the close that follows cancels the turn.
            if turn.client_gone {
                return turn.end();
            }
            tokio::select! {
                biased;
                code = session_lost(&mut self.watch, &self.state), if !turn.client_gone => {
                    // Poll access before output, including after the prompt
                    // answers: a busy stream must not starve its recheck.
                    turn.stop = Some(Stop::Close(code));
                    turn.disconnect().await;
                },
                _ = gateway_stop_signal(stopping), if !turn.client_gone => {
                    turn.stop = Some(Stop::Reconnect);
                    turn.disconnect().await;
                },
                update = updates.recv() => match update {
                    Ok(note) => {
                        if turn.relay(sender, note).await == Relayed::TurnEnded {
                            return turn.end();
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                                .with_attrs(json!({"session_id": session_id, "missed": missed})),
                            "dashboard chat fell behind the core's session stream; frames were lost"
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        turn.fail(sender, "the connection to the agent runtime was lost; the turn ended", "CORE_UNAVAILABLE").await;
                        return turn.end();
                    }
                },
                answered = &mut prompt => {
                    // Every frame reached the connection before its answer.
                    // Drain without waiting, but poll access before each
                    // update just as in the main loop. recv() being Pending
                    // can mean cooperative yielding, not an empty queue.
                    loop {
                        let update = match next_queued_update(
                            &mut self.watch, &self.state, stopping, &mut updates,
                        ).await {
                            Ok(update) => update,
                            Err(stop) => {
                                turn.stop = Some(stop);
                                turn.disconnect().await;
                                return turn.end();
                            }
                        };
                        match update {
                            Ok(note) => {
                                if turn.relay(sender, note).await == Relayed::TurnEnded {
                                    return turn.end();
                                }
                            }
                            Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                            Err(_) => break,
                        }
                    }
                    match answered {
                        // The per-operation check refused the prompt before
                        // its turn ran: present the credential again.
                        Err(ClientError::Rpc(error))
                            if error.code == AUTH_REQUIRED && !turn.relayed_any =>
                        {
                            return TurnEnd::AuthRequired;
                        }
                        // A prompt refused before its turn ran has no
                        // terminal event; this answer is the whole outcome.
                        Err(error) => match self.core.failure(error) {
                            CoreFailure::SessionEnded => {
                                turn.stop = Some(Stop::Close(WS_CLOSE_SESSION_ENDED));
                            }
                            // The core no longer has the conversation.
                            CoreFailure::NotFound => {
                                turn.fail(sender, CONVERSATION_CLOSED_MESSAGE, "CONVERSATION_CLOSED")
                                    .await;
                                turn.stop = Some(Stop::Close(WS_CLOSE_CONVERSATION_CLOSED));
                            }
                            failure => {
                                let (message, code) = failure_frame(&failure);
                                turn.fail(sender, &message, code).await;
                            }
                        },
                        // The turn ended, but its terminal event was lost.
                        Ok(_) => {
                            turn.fail(
                                sender,
                                "the turn finished, but its result was not received",
                                "TURN_RESULT_LOST",
                            )
                            .await;
                        }
                    }
                    return turn.end();
                },
                frame = receiver.next(), if !turn.client_gone => {
                    let text = match frame {
                        Some(Ok(Message::Text(text))) => text,
                        Some(Ok(Message::Ping(payload))) => {
                            if sender.write(Message::Pong(payload)).await.is_err() {
                                turn.disconnect().await;
                            }
                            continue;
                        }
                        // Ignored, but charged to the task's budget as in the
                        // other loops, so a flood can't hold off the session's
                        // recheck while the turn streams.
                        Some(Ok(Message::Pong(_) | Message::Binary(_))) => {
                            tokio::task::coop::consume_budget().await;
                            continue;
                        }
                        Some(Ok(Message::Close(_)) | Err(_)) | None => {
                            turn.disconnect().await;
                            continue;
                        }
                    };
                    // Mid-turn, the same check before acting on a frame. On a
                    // loss the chat ends, as when the session arm fires.
                    if let Err(code) =
                        crate::dashboard_session::session_admits_now(&mut self.watch, &self.state)
                            .await
                    {
                        turn.stop = Some(Stop::Close(code));
                        turn.disconnect().await;
                        continue;
                    }
                    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
                        let error = json!({
                            "type": "error",
                            "message": "Invalid JSON. Send {\"type\":\"message\",\"content\":\"your text\"}",
                            "code": "INVALID_JSON",
                        });
                        if send(sender, &error).await.is_err() {
                            turn.disconnect().await;
                        }
                        continue;
                    };
                    match parsed["type"].as_str() {
                        Some(crate::api_codex_usage::REQUEST) => {
                            if let Some(id) = crate::api_codex_usage::request_id(&parsed)
                                && send(sender, &crate::api_codex_usage::unavailable(id, "not_permitted")).await.is_err()
                            {
                                turn.disconnect().await;
                            }
                        }
                        Some("approval_response") => {
                            if is_sop_approval(&parsed) {
                                if send(sender, &sop_approval_refusal()).await.is_err() {
                                    turn.disconnect().await;
                                }
                            } else if let Some((request_id, decision)) = approval_decision(&parsed) {
                                let shown = turn.approval_receipts.remove(request_id);
                                if decision == "allow_always"
                                    && shown.as_ref().is_some_and(|frame| {
                                        frame["allow_always"].as_bool() == Some(false)
                                    })
                                {
                                    if let Some(frame) = shown {
                                        turn.approval_receipts
                                            .insert(request_id.to_string(), frame);
                                    }
                                    if send(sender, &unacknowledged_approval(true)).await.is_err()
                                        || if let Some(frame) = turn.approval_receipts.get(request_id)
                                        {
                                            send(sender, frame).await.is_err()
                                        } else {
                                            false
                                        }
                                    {
                                        turn.disconnect().await;
                                    }
                                    continue;
                                }
                                match self.approve(request_id, decision).await {
                                    Ok(result) if result.acknowledged => {}
                                    Ok(result) => {
                                        // Only the core can establish whether the bound
                                        // request was still pending when it refused an action.
                                        let retryable = result.retryable == Some(true);
                                        let shown = shown.filter(|_| retryable);
                                        if let Some(ref frame) = shown {
                                            turn.approval_receipts.insert(request_id.to_string(), frame.clone());
                                        }
                                        if send(sender, &unacknowledged_approval(retryable)).await.is_err()
                                            || if let Some(frame) = shown {
                                                send(sender, &frame).await.is_err()
                                            } else {
                                                false
                                            }
                                        {
                                            turn.disconnect().await;
                                        }
                                    }
                                    Err(code) => {
                                        if let Some(frame) = shown {
                                            turn.approval_receipts.insert(request_id.to_string(), frame);
                                        }
                                        turn.stop = Some(Stop::Close(code));
                                        turn.disconnect().await;
                                    }
                                }
                            }
                        }
                        Some("message") => {
                            let error = json!({
                                "type": "error",
                                "message": "a running turn can't be steered from this chat yet; send the message when the turn ends",
                                "code": "CAPABILITY_MISSING",
                            });
                            if send(sender, &error).await.is_err() {
                                turn.disconnect().await;
                            }
                        }
                        _ => {}
                    }
                },
                _ = tick_websocket_ping(ping), if !turn.client_gone => {
                    if sender.write(Message::Ping(Vec::new().into())).await.is_err() {
                        turn.disconnect().await;
                    }
                },
            }
        }
    }

    /// Answer an approval request on the core. An answer the core refuses
    /// for its connection's binding is sent again after the renewal only if
    /// the session still admits the chat, checked as before acting on a
    /// frame: the renewal can wait on the identity provider, and the core
    /// takes an answer on `sessions:update` alone. `Err` is the close code
    /// when it no longer does; the answer was not sent.
    // `&mut self`: a shared borrow held across the call would need `Chat:
    // Sync`, which the session watch's pending recheck is not.
    async fn approve(
        &mut self,
        request_id: &str,
        decision: &str,
    ) -> Result<zeroclaw_rpc_proto::types::SessionApproveResult, u16> {
        let session_id = self.core.core_id.clone();
        let answer = json!({
            "session_id": session_id,
            "request_id": request_id,
            "decision": decision,
        });
        let delivered = match self
            .core
            .send::<zeroclaw_rpc_proto::types::SessionApproveResult>(
                Method::SessionApprove,
                answer.clone(),
            )
            .await
        {
            Ok(Sent::Answered(result)) => Ok(result),
            Ok(Sent::Renewed) => {
                crate::dashboard_session::session_admits_now(&mut self.watch, &self.state).await?;
                self.core
                    .resend::<zeroclaw_rpc_proto::types::SessionApproveResult>(
                        Method::SessionApprove,
                        answer,
                    )
                    .await
            }
            Err(failure) => Err(failure),
        };
        match delivered {
            Ok(result) => {
                if !result.acknowledged {
                    // The request may have waited while access was revoked.
                    // Do not redisplay its preview without rechecking access.
                    crate::dashboard_session::session_admits_now(&mut self.watch, &self.state)
                        .await?;
                }
                Ok(result)
            }
            Err(failure) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(json!({
                            "session_id": session_id,
                            "request_id": request_id,
                            "error": format!("{failure:?}"),
                        })),
                    "dashboard chat approval was not delivered to the core"
                );
                Err(WS_CLOSE_GOING_AWAY)
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Relayed {
    Continue,
    TurnEnded,
}

/// One turn's relay from the core's session stream to the socket.
struct TurnRelay {
    client: Arc<RpcClient>,
    session_id: String,
    generation: u64,
    client_gone: bool,
    /// Whether any of the turn's frames reached this relay.
    relayed_any: bool,
    /// How the socket ends once the turn has.
    stop: Option<Stop>,
    meter: ContextMeter,
    /// Previews shown on this socket and not yet acknowledged by the core.
    /// These transient display copies are never an authorization authority.
    approval_receipts: BTreeMap<String, Value>,
}

impl TurnRelay {
    fn end(self) -> TurnEnd {
        match self.stop {
            Some(stop) => TurnEnd::Stop(stop),
            None if self.client_gone => TurnEnd::Stop(Stop::Gone),
            None => TurnEnd::Finished,
        }
    }

    /// The client left: nobody can answer the approvals it was shown, so
    /// they are refused rather than left to time out.
    async fn disconnect(&mut self) {
        self.client_gone = true;
        for (request_id, _) in std::mem::take(&mut self.approval_receipts) {
            refuse_unanswered(&self.client, &self.session_id, &request_id).await;
        }
    }

    async fn relay(&mut self, sender: &mut Sender, note: Notification) -> Relayed {
        if note.method != SESSION_UPDATE {
            return Relayed::Continue;
        }
        let Ok(event) = serde_json::from_value::<SessionUpdateEvent>(note.params) else {
            return Relayed::Continue;
        };
        if event_session(&event) != self.session_id {
            return Relayed::Continue;
        }
        self.relayed_any = true;
        let frame = match event {
            SessionUpdateEvent::TurnComplete {
                outcome,
                content,
                client_turn_generation,
                usage,
                ..
            } => {
                if client_turn_generation.is_some_and(|other| other != self.generation) {
                    return Relayed::Continue;
                }
                let frame = match outcome {
                    TurnCompletionOutcome::Completed => {
                        self.meter.done_frame(&content, usage.as_deref())
                    }
                    TurnCompletionOutcome::Cancelled => json!({ "type": "aborted" }),
                    TurnCompletionOutcome::Failed => json!({
                        "type": "error",
                        "message": "The agent could not finish this turn.",
                        "code": "AGENT_ERROR",
                    }),
                };
                if !self.client_gone && send(sender, &frame).await.is_err() {
                    self.disconnect().await;
                }
                return Relayed::TurnEnded;
            }
            SessionUpdateEvent::ApprovalRequest {
                request_id,
                tool_name,
                arguments_summary,
                timeout_secs,
                allow_always,
                ..
            } => {
                if self.client_gone {
                    refuse_unanswered(&self.client, &self.session_id, &request_id).await;
                    return Relayed::Continue;
                }
                let frame = json!({
                    "type": "approval_request",
                    "request_id": request_id,
                    "tool": tool_name,
                    "arguments_summary": arguments_summary,
                    "timeout_secs": timeout_secs,
                    "allow_always": allow_always.unwrap_or(true),
                });
                self.approval_receipts.insert(request_id, frame.clone());
                if send(sender, &frame).await.is_err() {
                    self.disconnect().await;
                }
                return Relayed::Continue;
            }
            SessionUpdateEvent::ContextUsage {
                input_tokens,
                max_context_tokens,
                model_context_window,
                ..
            } => {
                self.meter
                    .observe(input_tokens, max_context_tokens, model_context_window);
                return Relayed::Continue;
            }
            SessionUpdateEvent::BudgetWarning { .. } => return Relayed::Continue,
            // Delegate child activity is a live TUI affordance; the dashboard
            // chat frame protocol has no slot for it yet.
            SessionUpdateEvent::DelegateActivity { .. } => return Relayed::Continue,
            SessionUpdateEvent::PlanPersistence { .. } => return Relayed::Continue,
            SessionUpdateEvent::AgentMessageChunk { text, .. } => {
                json!({ "type": "chunk", "content": text })
            }
            SessionUpdateEvent::AgentThoughtChunk { text, .. } => {
                json!({ "type": "thinking", "content": text })
            }
            SessionUpdateEvent::ToolCall {
                tool_call_id,
                name,
                raw_input,
                ..
            } => {
                json!({ "type": "tool_call", "id": tool_call_id, "name": name, "args": raw_input })
            }
            SessionUpdateEvent::ToolResult {
                tool_call_id,
                name,
                raw_output,
                ..
            } => {
                json!({ "type": "tool_result", "id": tool_call_id, "name": name, "output": raw_output })
            }
            SessionUpdateEvent::Plan { entries, .. } => {
                json!({ "type": "plan", "entries": entries })
            }
            SessionUpdateEvent::HistoryTrimmed {
                dropped_messages,
                dropped_turns,
                kept_turns,
                reason,
                token_budget,
                tokens_before,
                tokens_after,
                tokens_before_source,
                tokens_after_source,
                unsatisfiable_floor,
                ..
            } => {
                self.meter
                    .trimmed(dropped_messages, tokens_after, tokens_after_source);
                history_trimmed_ws_frame(
                    dropped_messages,
                    dropped_turns,
                    kept_turns,
                    &reason,
                    token_budget,
                    tokens_before,
                    tokens_after,
                    tokens_before_source.map(|s| s.as_str()),
                    tokens_after_source.map(|s| s.as_str()),
                    unsatisfiable_floor,
                )
            }
        };
        if !self.client_gone && send(sender, &frame).await.is_err() {
            self.disconnect().await;
        }
        Relayed::Continue
    }

    async fn fail(&mut self, sender: &mut Sender, message: &str, code: &str) {
        if self.client_gone {
            return;
        }
        let error = json!({ "type": "error", "message": message, "code": code });
        if send(sender, &error).await.is_err() {
            self.disconnect().await;
        }
    }
}

fn event_session(event: &SessionUpdateEvent) -> &str {
    match event {
        SessionUpdateEvent::AgentMessageChunk { session_id, .. }
        | SessionUpdateEvent::AgentThoughtChunk { session_id, .. }
        | SessionUpdateEvent::ToolCall { session_id, .. }
        | SessionUpdateEvent::ToolResult { session_id, .. }
        | SessionUpdateEvent::ApprovalRequest { session_id, .. }
        | SessionUpdateEvent::ContextUsage { session_id, .. }
        | SessionUpdateEvent::Plan { session_id, .. }
        | SessionUpdateEvent::DelegateActivity { session_id, .. }
        | SessionUpdateEvent::PlanPersistence { session_id, .. }
        | SessionUpdateEvent::TurnComplete { session_id, .. }
        | SessionUpdateEvent::BudgetWarning { session_id, .. }
        | SessionUpdateEvent::HistoryTrimmed { session_id, .. } => session_id,
    }
}

/// What the core reported about the context during the turn, for the `done`
/// frame's context meter when the turn's usage does not say.
#[derive(Default)]
struct ContextMeter {
    last_input_tokens: Option<u64>,
    max_context_tokens: Option<u64>,
    model_context_window: Option<u64>,
    /// The count a later trim left, shown in place of `last_input_tokens`
    /// without replacing it, as the in-process chat does.
    display: ContextDisplay,
}

impl ContextMeter {
    fn observe(
        &mut self,
        input_tokens: Option<u64>,
        max_context_tokens: Option<u64>,
        model_context_window: Option<u64>,
    ) {
        self.last_input_tokens = input_tokens.or(self.last_input_tokens);
        self.max_context_tokens = max_context_tokens.or(self.max_context_tokens);
        self.model_context_window = model_context_window.or(self.model_context_window);
        // The core sends `context_usage` for each accepted call, with or
        // without usage, so it supersedes an earlier trim's count.
        self.display.accepted_call();
    }

    fn trimmed(
        &mut self,
        dropped_messages: usize,
        tokens_after: Option<u64>,
        tokens_after_source: Option<zeroclaw_api::agent::TokenCountSource>,
    ) {
        self.display
            .trimmed(dropped_messages, tokens_after, tokens_after_source);
    }

    /// The in-process chat's `done` frame, from the turn's usage as the
    /// core reports it. What the core did not report is `null`.
    fn done_frame(&self, full_response: &str, usage: Option<&TurnUsageTotals>) -> Value {
        let by_provider: Vec<Value> = usage
            .map(|usage| {
                usage
                    .usage_by_provider
                    .iter()
                    .map(|entry| {
                        json!({
                            "provider_ref": entry.provider_ref,
                            "model": entry.model,
                            "input_tokens": entry.input_tokens,
                            "output_tokens": entry.output_tokens,
                            "cached_input_tokens": entry.cached_input_tokens,
                            "cost_usd": entry.cost_usd,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let provider_ref = usage.and_then(|usage| usage.provider_ref.clone());
        let model = usage.and_then(|usage| usage.model.clone());
        let mut done = json!({
            "type": "done",
            "full_response": full_response,
            "input_tokens": usage.and_then(|usage| usage.input_tokens),
            "output_tokens": usage.and_then(|usage| usage.output_tokens),
            "tokens_used": usage.and_then(|usage| usage.tokens_used),
            "cost_usd": usage.and_then(|usage| usage.cost_usd),
            "model": model,
            "provider": provider_ref,
            "provider_ref": provider_ref,
            "max_context_tokens": usage
                .and_then(|usage| usage.max_context_tokens)
                .or(self.max_context_tokens),
            "last_input_tokens": usage
                .and_then(|usage| usage.last_input_tokens)
                .or(self.last_input_tokens),
            "last_serving_provider_ref": provider_ref,
            "last_serving_model": model,
            "usage_by_provider": by_provider,
        });
        if let Some(window) = usage
            .and_then(|usage| usage.model_context_window)
            .or(self.model_context_window)
        {
            done["model_context_window"] = Value::from(window);
        }
        crate::ws::add_trim_to_done(&self.display, &mut done);
        done
    }
}

fn is_sop_approval(parsed: &Value) -> bool {
    parsed["kind"].as_str() == Some("sop")
}

fn sop_approval_refusal() -> Value {
    json!({
        "type": "error",
        "message": "SOP approvals can't be recorded from this chat yet; approve the run from an operator session",
        "code": "CAPABILITY_MISSING",
    })
}

fn unacknowledged_approval(retryable: bool) -> Value {
    json!({
        "type": "error",
        "message": if retryable { "The approval action was not accepted; choose an available action" } else { "The approval request could not be confirmed; the turn may need to be retried" },
        "code": "APPROVAL_ACTION_UNAVAILABLE",
    })
}

/// The tool-approval answer in an `approval_response` frame, as the core's
/// decision name, or `None` when the frame lacks a request or a known
/// decision.
fn approval_decision(parsed: &Value) -> Option<(&str, &'static str)> {
    let request_id = parsed["request_id"].as_str().filter(|id| !id.is_empty())?;
    let decision = match parsed["decision"].as_str()? {
        "approve" => "allow_once",
        "always" => "allow_always",
        "deny" => "reject",
        _ => return None,
    };
    Some((request_id, decision))
}

/// Refuse an approval request whose viewer left.
async fn refuse_unanswered(client: &RpcClient, session_id: &str, request_id: &str) {
    let answer = json!({
        "session_id": session_id,
        "request_id": request_id,
        "decision": "reject",
    });
    if let Err(error) = client.request(Method::SessionApprove, answer).await {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
                json!({
                    "session_id": session_id,
                    "request_id": request_id,
                    "error": error.to_string(),
                })
            ),
            "approval left unanswered by a closed dashboard chat was not refused"
        );
    }
}

/// The error frame's text and code for a failure that does not end the
/// socket.
fn failure_frame(failure: &CoreFailure) -> (String, &'static str) {
    match failure {
        CoreFailure::Forbidden(message) => (message.clone(), "NOT_PERMITTED"),
        CoreFailure::NotFound => ("session not found".into(), "SESSION_NOT_FOUND"),
        CoreFailure::Refused(message) => (message.clone(), "CORE_REFUSED"),
        CoreFailure::Unavailable | CoreFailure::Lost(_) | CoreFailure::SessionEnded => (
            "the agent runtime is not reachable; try again".into(),
            "CORE_UNAVAILABLE",
        ),
        CoreFailure::ConversationLimit => (
            crate::dashboard_core::conversation_limit_message(),
            "CONVERSATION_LIMIT",
        ),
        CoreFailure::AgentNotDispatchable(alias) => {
            (not_dispatchable_message(alias), "AGENT_NOT_DISPATCHABLE")
        }
    }
}

/// Whether the live config has `alias` configured and able to take a turn
/// ([`takes_turns`]).
fn agent_takes_turns(state: &AppState, alias: &str) -> bool {
    state.config.read().agent(alias).is_some_and(takes_turns)
}

/// What a turn needs from an agent's config: enabled, with a model provider
/// and a risk profile. Not [`AliasedAgentConfig::is_dispatchable`], which
/// also wants a runtime profile: that one is optional, and a turn without it
/// runs on the global defaults.
fn takes_turns(agent: &AliasedAgentConfig) -> bool {
    agent.enabled
        && !agent.model_provider.trim().is_empty()
        && !agent.risk_profile.trim().is_empty()
}

/// 409 for a chat with an agent the account may use but that can't take a
/// turn now, as [`CoreCaller::open_chat`] answers once the handshake is done.
fn agent_not_dispatchable(alias: &str) -> Response {
    CoreFailure::AgentNotDispatchable(alias.to_string()).into_response()
}

/// Report a failure before a turn ran: the socket closes when the session
/// has ended, and otherwise stays open with an error frame.
async fn turn_failed(sender: &mut Sender, failure: CoreFailure) -> Option<Stop> {
    if matches!(failure, CoreFailure::SessionEnded) {
        return Some(Stop::Close(WS_CLOSE_SESSION_ENDED));
    }
    let limit = matches!(failure, CoreFailure::ConversationLimit);
    let (message, code) = failure_frame(&failure);
    let error = json!({ "type": "error", "message": message, "code": code });
    let stop = refusal(sender, &error).await;
    if limit {
        return stop.or(Some(Stop::Close(WS_CLOSE_CONVERSATION_LIMIT)));
    }
    stop
}

/// The conversation was closed under this socket: say so and close.
async fn conversation_closed(sender: &mut Sender) -> Option<Stop> {
    let error = json!({
        "type": "error",
        "message": CONVERSATION_CLOSED_MESSAGE,
        "code": "CONVERSATION_CLOSED",
    });
    refusal(sender, &error)
        .await
        .or(Some(Stop::Close(WS_CLOSE_CONVERSATION_CLOSED)))
}

/// Send an error frame; the socket ends only when the peer is gone.
async fn refusal(sender: &mut Sender, frame: &Value) -> Option<Stop> {
    send(sender, frame).await.err().map(|_| Stop::Gone)
}

async fn finish(sender: &mut Sender, receiver: &mut Receiver, stop: Stop) {
    match stop {
        Stop::Gone => {}
        Stop::Reconnect => {
            close_for_reconnect(&mut sender.sink, receiver, "gateway restarting").await;
        }
        Stop::Close(code) => {
            let reason = match code {
                WS_CLOSE_CONVERSATION_LIMIT => "conversation limit reached",
                WS_CLOSE_CONVERSATION_CLOSED => "conversation closed",
                _ => SESSION_ENDED_REASON,
            };
            close_with(&mut sender.sink, receiver, code, reason).await;
        }
    }
}

async fn send(sender: &mut Sender, frame: &Value) -> Result<(), axum::Error> {
    sender.write(Message::Text(frame.to_string().into())).await
}
