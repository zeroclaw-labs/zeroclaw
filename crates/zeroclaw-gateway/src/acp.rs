//! ACP-over-WebSocket gateway endpoint.

use super::AppState;
use crate::chat_core::WS_CLOSE_CONVERSATION_LIMIT;
use crate::core_rpc::CoreRpc;
use crate::dashboard_core::{CoreBinding, CoreFailure, Place, take_conversation_place};
use crate::dashboard_session::{
    DashboardAuth, DashboardCaller, SessionWatch, WS_CLOSE_SESSION_ENDED, session_lost,
};
use axum::{
    Extension,
    extract::{
        Query, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::HeaderMap,
    response::IntoResponse,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use zeroclaw_api::grants::ResolvedGrants;
use zeroclaw_api::jsonrpc::OUTBOUND_ID_PREFIX;
use zeroclaw_api::jsonrpc::error_codes::{
    FORBIDDEN, INVALID_REQUEST, SESSION_BUSY, SESSION_NOT_FOUND,
};
use zeroclaw_channels::orchestrator::acp_server::{
    AcpServer, AcpServerConfig, GatewayModelSelector, OperatorRouteMeta, OperatorRouteProbe,
};
use zeroclaw_infra::acp_session_store::AcpSessionStore;
use zeroclaw_infra::session_queue::{SessionActorQueue, SessionGuard, SessionQueueError};
use zeroclaw_rpc_proto::MAX_FRAME_BYTES;

const ACP_WS_PROTOCOL: &str = "zeroclaw.acp.v1";
const MAX_BUFFERED_TURN_EVENTS: usize = 4096;

/// One sequenced frame emitted by an in-flight ACP turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AcpTurnEventFrame {
    pub(crate) seq: u64,
    pub(crate) payload: String,
    pub(crate) is_terminal: bool,
}

struct ActiveAcpTurn {
    principal_id: Option<String>,
    events: VecDeque<AcpTurnEventFrame>,
    identity: uuid::Uuid,
    started_at: chrono::DateTime<chrono::Utc>,
    server: Weak<AcpServer>,
    pending: HashMap<String, AcpTurnEventFrame>,
    next_seq: u64,
    completed: bool,
    tx: broadcast::Sender<AcpTurnEventFrame>,
    cancel: CancellationToken,
    guard: Option<SessionGuard>,
    scoped_place: Option<Weak<ScopedChatPlace>>,
}

/// Snapshot + live receiver returned when a reconnected socket reattaches to
/// an in-flight ACP turn.
pub(crate) struct AcpTurnAttachment {
    origin: Weak<AcpServer>,
    after_seq: u64,
    pub(crate) replay: Vec<AcpTurnEventFrame>,
    pub(crate) live: broadcast::Receiver<AcpTurnEventFrame>,
    pub(crate) completed: bool,
    pub(crate) turn_id: uuid::Uuid,
    pub(crate) truncated: bool,
}

impl AcpTurnAttachment {
    /// Replace this socket's previous reader before acknowledging the new cursor.
    async fn send_to_socket(
        self,
        sid: &str,
        request_id: serde_json::Value,
        reader: &mut Option<tokio::task::JoinHandle<()>>,
        wire: &mpsc::Sender<String>,
        socket_server: &Arc<AcpServer>,
    ) {
        if let Some(old) = reader.take() {
            old.abort();
            let _ = old.await;
        }
        let ack = serde_json::json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {
                "sessionId": sid,
                "inFlight": !self.completed,
                "replayed": self.replay.len(),
                "truncated": self.truncated,
                "turnId": self.turn_id.to_string(),
            }
        });
        if wire.send(ack.to_string()).await.is_err() {
            return;
        }
        // The originating socket already receives live output, including the
        // JSON-RPC response with its original prompt id, from its output bridge.
        let needs_live = !self.completed && !self.origin.ptr_eq(&Arc::downgrade(socket_server));
        if self.replay.is_empty() && !needs_live {
            return;
        }
        let sid = sid.to_owned();
        let wire = wire.clone();
        let replay_server = Arc::clone(socket_server);
        *reader = Some(zeroclaw_spawn::spawn!(async move {
            let mut last_seq = self.after_seq;
            for event in self.replay {
                last_seq = last_seq.max(event.seq);
                let done = event.is_terminal;
                if wire
                    .send(replay_payload(&sid, self.turn_id, event, &replay_server).await)
                    .await
                    .is_err()
                    || done
                {
                    return;
                }
            }
            if !needs_live {
                return;
            }
            let mut rx = self.live;
            loop {
                match rx.recv().await {
                    Ok(event) if event.seq > last_seq => {
                        last_seq = event.seq;
                        let done = event.is_terminal;
                        if wire
                            .send(replay_payload(&sid, self.turn_id, event, &replay_server).await)
                            .await
                            .is_err()
                            || done
                        {
                            break;
                        }
                    }
                    Ok(_) => (),
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let gap = serde_json::json!({"jsonrpc":"2.0","method":"_zeroclaw/replay_gap","params":{"sessionId":sid,"afterSeq":last_seq}});
                        let _ = wire.send(gap.to_string()).await;
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }));
    }
}

/// Gateway-shared registry of in-flight ACP turns, backed by [`SessionActorQueue`]
/// for per-session serialization and bounded in-memory event replay on reload.
pub(crate) struct AcpTurnHub {
    queue: Arc<SessionActorQueue>,
    turns: StdMutex<HashMap<String, ActiveAcpTurn>>,
    turn_started: tokio::sync::Notify,
    /// Only in-flight model requests. The stored title lives in the ACP row.
    pending_titles: StdMutex<HashSet<String>>,
}

impl AcpTurnHub {
    pub(crate) fn new(queue: Arc<SessionActorQueue>) -> Self {
        Self {
            queue,
            turns: StdMutex::new(HashMap::new()),
            turn_started: tokio::sync::Notify::new(),
            pending_titles: StdMutex::new(HashSet::new()),
        }
    }

    /// Try to acquire the per-session [`SessionActorQueue`] permit and register
    /// an active turn for `session_id`.
    async fn start_turn(
        &self,
        session_id: &str,
        principal_id: Option<String>,
        cancel: CancellationToken,
        server: Weak<AcpServer>,
        scoped_place: Option<Weak<ScopedChatPlace>>,
    ) -> Result<(), SessionQueueError> {
        let permit = self.queue.try_acquire(session_id).await?;
        let (tx, _) = broadcast::channel(256);
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        turns.insert(
            session_id.to_string(),
            ActiveAcpTurn {
                principal_id,
                events: VecDeque::new(),
                identity: uuid::Uuid::new_v4(),
                started_at: chrono::Utc::now(),
                server,
                pending: HashMap::new(),
                next_seq: 1,
                completed: false,
                tx,
                cancel,
                guard: Some(permit),
                scoped_place,
            },
        );
        self.turn_started.notify_waiters();
        Ok(())
    }

    /// Append a notification or terminal frame to an active turn and fan it
    /// out to any reattached sockets in exact sequence order.
    pub(crate) fn record_frame(
        &self,
        session_id: &str,
        payload: String,
        is_terminal: bool,
    ) -> Option<AcpTurnEventFrame> {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let turn = turns.get_mut(session_id)?;
        let mut parsed: serde_json::Value = serde_json::from_str(&payload).ok()?;
        // Selection acknowledges this socket's choice. The next socket gets
        // fresh operator metadata on resume. Do not replay the old default
        // or consume a sequence number for this connection-only notice.
        if !is_terminal && parsed["method"] == "_zeroclaw/session/model_selected" {
            return None;
        }
        let seq = turn.next_seq;
        turn.next_seq = turn.next_seq.saturating_add(1);
        let envelope = if is_terminal {
            parsed.get_mut("result")
        } else {
            parsed.get_mut("params")
        };
        if let Some(body) = envelope.filter(|body| body.is_object()) {
            body["_meta"]["zeroclawTurn"] = turn_metadata(session_id, turn.identity, seq);
        }
        let request_id = parsed
            .get("method")
            .and_then(|_| parsed.get("id"))
            .and_then(|id| id.as_str())
            .map(str::to_owned);
        if let Some(id) = &request_id {
            parsed["id"] = format!("{OUTBOUND_ID_PREFIX}{}:{id}", turn.identity).into();
        }
        let payload = parsed.to_string();
        let frame = AcpTurnEventFrame {
            seq,
            payload,
            is_terminal,
        };
        if let Some(id) = request_id {
            turn.pending.insert(id, frame.clone());
        }
        if turn.events.len() == MAX_BUFFERED_TURN_EVENTS {
            turn.events.pop_front();
        }
        turn.events.push_back(frame.clone());
        if is_terminal {
            turn.completed = true;
        }
        let _ = turn.tx.send(frame.clone());
        Some(frame)
    }

    /// Release admission immediately but keep the terminal response available across a reload.
    pub(crate) fn finish_turn(self: &Arc<Self>, session_id: &str) {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let Some(turn) = turns.get_mut(session_id) else {
            return;
        };
        turn.guard.take();
        turn.pending.clear();
        turn.completed = true;
        turn.server = Weak::new();
        let identity = turn.identity;
        let hub = Arc::downgrade(self);
        let sid = session_id.to_owned();
        zeroclaw_spawn::spawn!(async move {
            tokio::time::sleep(std::time::Duration::from_secs(120)).await;
            if let Some(hub) = hub.upgrade() {
                let mut turns = hub.turns.lock().unwrap_or_else(|e| e.into_inner());
                if turns
                    .get(&sid)
                    .is_some_and(|turn| turn.identity == identity)
                {
                    turns.remove(&sid);
                }
            }
        });
    }

    /// A fast follow-up or a replacement socket can finish a second turn
    /// before the first title request completes. Share that request.
    fn request_title(
        self: &Arc<Self>,
        sid: &str,
        result: &serde_json::Value,
        store: &Arc<AcpSessionStore>,
        config: &zeroclaw_config::live::LiveConfigHandle,
        events: &broadcast::Sender<serde_json::Value>,
    ) {
        let meta = &result["_meta"]["zeroclaw"];
        if result["stopReason"] != "end_turn"
            || meta["transcriptPersisted"] != true
            || !config.read().gateway.session_titles
        {
            return;
        }
        let (Some(provider), Some(model)) = (meta["providerRef"].as_str(), meta["model"].as_str())
        else {
            return;
        };
        if !self
            .pending_titles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(sid.to_owned())
        {
            return;
        }
        let hub = Arc::clone(self);
        let store = Arc::clone(store);
        let sid = sid.to_owned();
        let config = config.clone();
        let events = events.clone();
        let provider = provider.to_owned();
        let model = model.to_owned();
        zeroclaw_spawn::spawn!(async move {
            let result = crate::session_title::request_acp_title(
                store, &sid, &config, &events, &provider, &model,
            )
            .await;
            hub.pending_titles
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&sid);
            if let Err(error) = result {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Read)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(serde_json::json!({"error": error.to_string()})),
                    "Could not read the ACP conversation for a title"
                );
            }
        });
    }

    fn recover_scoped_place(
        &self,
        session_id: &str,
        principal: &str,
        sign_in: &Arc<CoreBinding>,
    ) -> Option<ScopedChatSocket> {
        let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let turn = turns.get(session_id)?;
        if turn.completed || turn.principal_id.as_deref() != Some(principal) {
            return None;
        }
        let place = turn.scoped_place.as_ref()?.upgrade()?;
        if !place.budget.belongs_to_sign_in(sign_in) {
            return None;
        }
        place.attach()
    }

    fn answer(
        &self,
        session_id: &str,
        principal: Option<&str>,
        id: &str,
        response: &serde_json::Value,
    ) -> bool {
        let Some((identity, request)) = id
            .strip_prefix(OUTBOUND_ID_PREFIX)
            .and_then(|id| id.split_once(':'))
        else {
            return false;
        };
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let Some(turn) = turns.get_mut(session_id) else {
            return false;
        };
        if turn.principal_id.as_deref() != principal
            || uuid::Uuid::parse_str(identity).ok() != Some(turn.identity)
            || turn.pending.remove(request).is_none()
        {
            return false;
        }
        if let Some(server) = turn.server.upgrade() {
            server.answer_request(request, response);
            return true;
        }
        false
    }

    /// Reattach to an active turn for `session_id`, enforcing exact principal
    /// ownership. Returns `Ok(None)` when no turn is currently in flight,
    /// `Err(FORBIDDEN)` when owned by another principal, and `Ok(Some(_))` with
    /// ordered replay events plus a live broadcast stream. A cursor applies
    /// only to the turn that issued it.
    pub(crate) fn reattach(
        &self,
        session_id: &str,
        principal_id: Option<&str>,
        cursor: Option<(uuid::Uuid, u64)>,
        active_only: bool,
        accept_partial: bool,
    ) -> Result<Option<AcpTurnAttachment>, i32> {
        let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let Some(turn) = turns.get(session_id) else {
            return Ok(None);
        };
        if turn.principal_id.as_deref() != principal_id {
            return Err(FORBIDDEN);
        }
        if active_only && turn.completed {
            return Ok(None);
        }
        let after_seq = cursor
            .filter(|(turn_id, _)| *turn_id == turn.identity)
            .map_or(0, |(_, seq)| seq);
        let truncated = turn
            .events
            .front()
            .is_some_and(|e| e.seq > after_seq.saturating_add(1));
        if truncated && !accept_partial {
            return Err(zeroclaw_api::jsonrpc::error_codes::INVALID_PARAMS);
        }
        let mut replay: Vec<_> = turn
            .events
            .iter()
            .filter(|e| {
                e.seq > after_seq && {
                    let request = serde_json::from_str::<serde_json::Value>(&e.payload)
                        .ok()
                        .is_some_and(|v| v.get("method").is_some() && v.get("id").is_some());
                    !request || turn.pending.values().any(|pending| pending.seq == e.seq)
                }
            })
            .cloned()
            .collect();
        // Include unanswered requests even when they have left the ring.
        let first_buffered = turn.events.front().map_or(turn.next_seq, |frame| frame.seq);
        replay.extend(
            turn.pending
                .values()
                .filter(|e| e.seq <= after_seq || e.seq < first_buffered)
                .cloned(),
        );
        replay.sort_by_key(|e| e.seq);
        Ok(Some(AcpTurnAttachment {
            origin: turn.server.clone(),
            after_seq,
            replay,
            live: turn.tx.subscribe(),
            completed: turn.completed,
            turn_id: turn.identity,
            truncated,
        }))
    }

    fn running_server(&self, session_id: &str, owner: Option<&str>) -> Option<Arc<AcpServer>> {
        let turns = self.turns.lock().unwrap_or_else(|error| error.into_inner());
        let turn = turns.get(session_id)?;
        if turn.completed || turn.principal_id.as_deref() != owner {
            return None;
        }
        turn.server.upgrade()
    }

    /// Return the live turn metadata for the operator session APIs.
    pub(crate) fn operator_running_turn(
        &self,
        session_id: &str,
    ) -> Option<(uuid::Uuid, chrono::DateTime<chrono::Utc>)> {
        let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let turn = turns.get(session_id)?;
        (!turn.completed && turn.principal_id.is_none()).then_some((turn.identity, turn.started_at))
    }

    /// Cancel matching turns while waiting for the operator's delete permit.
    /// Queued prompts ahead of the delete can acquire the permit after the
    /// first turn exits. Cancel those too as soon as they register.
    pub(crate) async fn acquire_for_webchat_delete(
        &self,
        session_id: &str,
    ) -> Result<SessionGuard, SessionQueueError> {
        let acquire = self.queue.acquire(session_id);
        tokio::pin!(acquire);
        loop {
            let started = self.turn_started.notified();
            let _ = self.cancel_turn(session_id, None);
            tokio::select! {
                permit = &mut acquire => return permit,
                () = started => {}
            }
        }
    }

    /// Forget the replay buffer after deleting the conversation under its queue permit.
    pub(crate) fn forget_deleted_webchat(&self, permit: &SessionGuard) {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        turns.remove(permit.session_id());
    }

    /// Cancel an active turn if owned by `principal_id`.
    pub(crate) fn cancel_turn(
        &self,
        session_id: &str,
        principal_id: Option<&str>,
    ) -> Result<bool, i32> {
        let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        let Some(turn) = turns.get(session_id) else {
            return Ok(false);
        };
        if turn.principal_id.as_deref() != principal_id {
            return Err(FORBIDDEN);
        }
        if turn.completed {
            return Ok(false);
        }
        turn.cancel.cancel();
        Ok(true)
    }
}

#[derive(Debug, Deserialize)]
pub struct AcpQuery {
    token: Option<String>,
    /// Connection-scoped default agent alias. Used when `session/new` omits
    /// `agentAlias`, so spec-vanilla one-agent-per-endpoint ACP clients can
    /// address each configured agent via its own URL. Validated exactly like
    /// an explicit `agentAlias` at `session/new`; ignored by session restore.
    agent: Option<String>,
    /// The existing conversation to restore when reconnecting.
    #[serde(rename = "resumeSession")]
    resume_session: Option<String>,
}

struct ScopedChatPlace {
    budget: Place,
    attached: AtomicBool,
}

impl ScopedChatPlace {
    fn attach(self: &Arc<Self>) -> Option<ScopedChatSocket> {
        self.attached
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(ScopedChatSocket(Arc::clone(self)))
    }
}

/// The single interactive socket using a conversation's budget slot.
struct ScopedChatSocket(Arc<ScopedChatPlace>);

impl Drop for ScopedChatSocket {
    fn drop(&mut self) {
        self.0.attached.store(false, Ordering::Release);
    }
}

struct ScopedAcpChat {
    principal_id: String,
    grants: Arc<dyn Fn() -> Option<ResolvedGrants> + Send + Sync>,
    socket: ScopedChatSocket,
    recovery_session: Option<String>,
}

pub(crate) async fn handle_ws_acp(
    Extension(turn_hub): Extension<Arc<AcpTurnHub>>,
    State(state): State<AppState>,
    dashboard: Option<Extension<Arc<DashboardAuth>>>,
    core: Option<Extension<CoreRpc>>,
    #[cfg(test)] extensions: axum::http::Extensions,
    Query(params): Query<AcpQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    let ws = if headers
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|protos| protos.split(',').any(|p| p.trim() == ACP_WS_PROTOCOL))
    {
        ws.protocols([ACP_WS_PROTOCOL])
    } else {
        ws
    };

    let mut auth_subject = None;
    let mut session_watch = None;
    let mut scoped = None;

    if state.pairing.require_pairing() {
        if let Some(token) = extract_ws_token(&headers, params.token.as_deref()) {
            let Some(hash) = state.pairing.authenticate_and_hash(token) else {
                return (
                    axum::http::StatusCode::UNAUTHORIZED,
                    "Unauthorized - provide Authorization header, Sec-WebSocket-Protocol bearer, or ?token= query param",
                )
                    .into_response();
            };
            auth_subject = Some(hash);
        } else if let Some(caller) = crate::dashboard_session::current_caller() {
            match (caller, dashboard) {
                (DashboardCaller::Session(session), Some(Extension(auth))) => {
                    let is_admin = session.is_admin();
                    if is_admin {
                        session_watch = Some(SessionWatch::new(auth, session, true, &state));
                    } else {
                        let Some(agent) = params.agent.as_deref() else {
                            return (
                                axum::http::StatusCode::BAD_REQUEST,
                                "Scoped chat requires an agent",
                            )
                                .into_response();
                        };
                        if !crate::dashboard_core::may_chat(&session.grants)
                            || !session.grants.may_use_agent(agent)
                        {
                            return (axum::http::StatusCode::FORBIDDEN, "Chat access denied")
                                .into_response();
                        }
                        let Some(Extension(core)) = core else {
                            return CoreFailure::Unavailable.into_response();
                        };
                        let Some(binding) = auth.core_binding(&session) else {
                            return CoreFailure::SessionEnded.into_response();
                        };
                        let principal_id = session.principal().id.as_str().to_string();
                        let recovered = params.resume_session.as_ref().and_then(|sid| {
                            turn_hub.recover_scoped_place(sid, &principal_id, &binding)
                        });
                        let (socket, recovery_session) = if let Some(socket) = recovered {
                            (socket, params.resume_session.clone())
                        } else {
                            let budget = match take_conversation_place(
                                &core,
                                &binding,
                                &principal_id,
                            ) {
                                Ok(place) => place,
                                Err(CoreFailure::ConversationLimit) => {
                                    return ws.on_upgrade(|mut socket| async move {
                                        let _ = socket.send(Message::Close(Some(CloseFrame {
                                            code: WS_CLOSE_CONVERSATION_LIMIT,
                                            reason: crate::dashboard_core::conversation_limit_message().into(),
                                        }))).await;
                                    }).into_response();
                                }
                                Err(error) => return error.into_response(),
                            };
                            (
                                ScopedChatSocket(Arc::new(ScopedChatPlace {
                                    budget,
                                    attached: AtomicBool::new(true),
                                })),
                                None,
                            )
                        };
                        let auth_for_grants = Arc::clone(&auth);
                        let session_for_grants = Arc::clone(&session);
                        scoped = Some(ScopedAcpChat {
                            principal_id,
                            grants: Arc::new(move || {
                                auth_for_grants.chat_grants(&session_for_grants)
                            }),
                            socket,
                            recovery_session,
                        });
                        session_watch =
                            Some(SessionWatch::for_acp_chat(auth, session, agent, &state));
                    }
                }
                (DashboardCaller::Rejected(_), _) => {
                    return (
                        axum::http::StatusCode::UNAUTHORIZED,
                        "Unauthorized - dashboard session is no longer valid",
                    )
                        .into_response();
                }
                _ => {
                    return (
                        axum::http::StatusCode::UNAUTHORIZED,
                        "Unauthorized - provide Authorization header, Sec-WebSocket-Protocol bearer, or ?token= query param",
                    )
                        .into_response();
                }
            }
        } else {
            return (
                axum::http::StatusCode::UNAUTHORIZED,
                "Unauthorized - provide Authorization header, Sec-WebSocket-Protocol bearer, or ?token= query param",
            )
                .into_response();
        }
    }

    let ws = if scoped.is_some() {
        ws.max_frame_size(MAX_FRAME_BYTES as usize)
            .max_message_size(MAX_FRAME_BYTES as usize)
    } else {
        ws
    };

    #[cfg(test)]
    let codex_usage_lookup = extensions
        .get::<Arc<dyn crate::api_codex_usage::CodexUsageLookup>>()
        .cloned();

    let caller = AcpSocketCaller {
        auth_subject,
        session_watch,
        scoped,
        #[cfg(test)]
        codex_usage_lookup,
    };

    let mut response = ws
        .on_upgrade(move |socket| handle_socket(socket, state, params.agent, caller, turn_hub))
        .into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

struct AcpSocketCaller {
    auth_subject: Option<String>,
    session_watch: Option<SessionWatch>,
    scoped: Option<ScopedAcpChat>,
    #[cfg(test)]
    codex_usage_lookup: Option<Arc<dyn crate::api_codex_usage::CodexUsageLookup>>,
}

type PendingCodexUsage = (
    serde_json::Value,
    std::pin::Pin<Box<dyn std::future::Future<Output = (String, serde_json::Value)> + Send>>,
);

async fn handle_socket(
    socket: WebSocket,
    state: AppState,
    default_agent: Option<String>,
    caller: AcpSocketCaller,
    turn_hub: Arc<AcpTurnHub>,
) {
    let AcpSocketCaller {
        auth_subject,
        mut session_watch,
        scoped,
        #[cfg(test)]
        codex_usage_lookup,
    } = caller;
    #[cfg(test)]
    let codex_usage_lookup: Arc<dyn crate::api_codex_usage::CodexUsageLookup> =
        codex_usage_lookup.unwrap_or_else(|| Arc::new(crate::api_codex_usage::NativeCodexUsage));
    #[cfg(not(test))]
    let codex_usage_lookup: Arc<dyn crate::api_codex_usage::CodexUsageLookup> =
        Arc::new(crate::api_codex_usage::NativeCodexUsage);
    let principal_id = scoped.as_ref().map(|scope| scope.principal_id.clone());
    let scoped_grants = scoped.as_ref().map(|scope| Arc::clone(&scope.grants));
    let (mut sender, mut receiver) = socket.split();
    let (input_tx, input_rx) = mpsc::channel::<String>(256);
    let (output_tx, mut output_rx) = mpsc::channel::<String>(256);
    let (wire_tx, mut wire_rx) = mpsc::channel::<String>(256);

    let mut shutdown_rx = state.shutdown_tx.subscribe();

    let config = state.config.read().clone();
    let operator_cutover = config.gateway.acp_webchat_cutover && principal_id.is_none();
    let mut events = state.event_tx.subscribe();
    let acp_config = AcpServerConfig {
        max_sessions: if scoped.is_some() {
            config.acp.max_sessions.min(1)
        } else {
            config.acp.max_sessions
        },
        session_timeout_secs: config.acp.session_timeout_secs,
    };
    let store = AcpSessionStore::new(&config.data_dir)
        .map(Arc::new)
        .inspect_err(|e| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": e.to_string()})),
                "Failed to open ACP session store"
            );
        })
        .ok();
    // The dashboard sends the choice. This callback checks current authority
    // when the ACP session admits that prompt, including after a queue wait.
    let model_selector: Option<GatewayModelSelector> = operator_cutover.then(|| {
        let pairing = Arc::clone(&state.pairing);
        let auth_subject = auth_subject.clone();
        let config = state.config.clone();
        let admin_check = session_watch.as_ref().map(SessionWatch::operator_check);
        Arc::new(
            move |agent: &zeroclaw_runtime::agent::Agent, installed, choice: &serde_json::Value| {
                let admin = admin_check.as_ref().is_some_and(|check| check());
                let allowed = crate::chat_model::allowed(&pairing, auth_subject.as_deref(), admin);
                crate::chat_model::prepare(agent, &config, installed, choice, allowed)
            },
        ) as GatewayModelSelector
    });
    let operator_route_probe: Option<OperatorRouteProbe> = scoped.is_none().then(|| {
        let published = state.config.clone();
        let pairing = Arc::clone(&state.pairing);
        let auth_subject = auth_subject.clone();
        let admin_check = session_watch
            .as_ref()
            .map(crate::dashboard_session::SessionWatch::operator_check);
        Arc::new(move |agent: &zeroclaw_runtime::agent::Agent| {
            let admin = admin_check.as_ref().is_some_and(|check| check());
            crate::api_codex_usage::operator(&pairing, auth_subject.as_deref(), admin).then(|| {
                let route = crate::codex_usage_route::active_route_installed(agent);
                let mut active_route = serde_json::json!({
                    "primaryProviderRef": route.primary_provider_ref,
                    "primaryModel": route.primary_model,
                    "promptRouted": route.prompt_routed,
                });
                if operator_cutover
                    && crate::chat_model::allowed(&pairing, auth_subject.as_deref(), admin)
                    && let Some(cfg) = published
                        .read()
                        .agent(agent.installed_model_route().agent_alias)
                {
                    active_route["agentDefaultProvider"] = serde_json::json!(cfg.model_provider);
                }
                OperatorRouteMeta {
                    codex_usage_available: crate::codex_usage_route::supports_installed(agent),
                    active_route,
                }
            })
        }) as OperatorRouteProbe
    });
    let title_store = store.clone().filter(|_| operator_cutover);
    let title_config = state.config.clone();
    let title_events = state.event_tx.clone();
    let canvas_store = state.canvas_store.clone();
    let server = if let Some(store) = store {
        Arc::new(
            AcpServer::new_with_live_config_and_writer_and_store(
                state.config.clone(),
                state.agent_lifecycle.clone(),
                acp_config,
                output_tx,
                store,
            )
            .with_lifecycle_domain(Arc::clone(&state.acp_lifecycle))
            .with_canvas_store(canvas_store)
            .with_sop_engine(state.sop_engine.clone(), state.sop_audit.clone())
            .with_cost_tracker(state.cost_tracker.clone())
            .with_allow_webchat_policy(true)
            .with_principal_id(principal_id.clone())
            .with_scoped_grants(scoped_grants)
            .with_operator_route_probe(operator_route_probe.clone())
            .with_gateway_model_selector(model_selector.clone())
            .with_connection_default_agent(default_agent),
        )
    } else {
        Arc::new(
            AcpServer::new_with_live_config_and_writer(
                state.config.clone(),
                state.agent_lifecycle.clone(),
                acp_config,
                output_tx,
            )
            .with_lifecycle_domain(Arc::clone(&state.acp_lifecycle))
            .with_canvas_store(canvas_store)
            .with_sop_engine(state.sop_engine.clone(), state.sop_audit.clone())
            .with_cost_tracker(state.cost_tracker.clone())
            .with_allow_webchat_policy(true)
            .with_principal_id(principal_id.clone())
            .with_scoped_grants(scoped_grants)
            .with_operator_route_probe(operator_route_probe)
            .with_gateway_model_selector(model_selector)
            .with_connection_default_agent(default_agent),
        )
    };
    server.arm_live_holder();

    let server_for_run = Arc::clone(&server);
    let server_task = zeroclaw_spawn::spawn!(server_for_run.run_messages(input_rx));

    // Track in-flight prompt request ids -> session ids on this connection so
    // outgoing `session/update` notifications and terminal prompt responses are
    // mirrored into `AcpTurnHub` for reload reattachment.
    let active_prompts: Arc<StdMutex<HashMap<String, String>>> =
        Arc::new(StdMutex::new(HashMap::new()));

    let local_generations = Arc::new(StdMutex::new(HashMap::<String, u64>::new()));
    let output_generations = Arc::clone(&local_generations);
    let hub_for_output = Arc::clone(&turn_hub);
    let prompts_for_output = Arc::clone(&active_prompts);
    let wire_tx_for_output = wire_tx.clone();
    let output_bridge = zeroclaw_spawn::spawn!(async move {
        while let Some(mut line) = output_rx.recv().await {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&line) {
                if let Some(method) = parsed.get("method").and_then(serde_json::Value::as_str)
                    && (method == "session/update"
                        || method.starts_with("_zeroclaw/")
                        || method == "session/request_permission"
                        || method == "elicitation/create")
                    && let Some(sid) = parsed
                        .get("params")
                        .and_then(|p| p.get("sessionId").or_else(|| p.get("session_id")))
                        .and_then(serde_json::Value::as_str)
                {
                    if prompts_for_output
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .values()
                        .any(|v| v == sid)
                        && let Some(frame) = hub_for_output.record_frame(sid, line.clone(), false)
                    {
                        line = frame.payload;
                    }
                } else if let Some(id) = parsed.get("id")
                    && (parsed.get("result").is_some() || parsed.get("error").is_some())
                {
                    let id_key = id.to_string();
                    let finished_sid = prompts_for_output
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id_key);
                    if let Some(sid) = finished_sid {
                        if let Some(frame) = hub_for_output.record_frame(&sid, line.clone(), true) {
                            line = frame.payload;
                        }
                        let generation = hub_for_output.queue.advance_generation(&sid);
                        output_generations
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(sid.clone(), generation);
                        hub_for_output.finish_turn(&sid);
                        if let Some(store) = &title_store {
                            hub_for_output.request_title(
                                &sid,
                                &parsed["result"],
                                store,
                                &title_config,
                                &title_events,
                            );
                        }
                    }
                }
            }
            let _ = wire_tx_for_output.send(line).await;
        }
    });

    let close_signal = Arc::new(tokio::sync::Notify::new());
    let close_code: Arc<StdMutex<Option<(u16, &'static str)>>> = Arc::new(StdMutex::new(None));
    let close_signal_out = Arc::clone(&close_signal);
    let close_code_out = Arc::clone(&close_code);
    let output_task = zeroclaw_spawn::spawn!(async move {
        loop {
            tokio::select! {
                biased;
                () = close_signal_out.notified() => {
                    let frame = close_code_out
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take();
                    if let Some((code, reason)) = frame {
                        let _ = sender
                            .send(Message::Close(Some(CloseFrame {
                                code,
                                reason: reason.into(),
                            })))
                            .await;
                    }
                    break;
                }
                line = wire_rx.recv() => {
                    let Some(line) = line else { break; };
                    if sender.send(Message::Text(line.into())).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let revoked_token = CancellationToken::new();
    // A socket has at most one replay reader per admitted session.
    let mut attached_sessions = HashMap::<String, Option<tokio::task::JoinHandle<()>>>::new();
    let mut pending_codex_usage: Option<PendingCodexUsage> = None;

    loop {
        tokio::select! {
            code = session_lost(&mut session_watch, &state) => {
                pending_codex_usage = None;
                revoked_token.cancel();
                server.cancel_active_turns();
                *close_code.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((code, if code == WS_CLOSE_SESSION_ENDED { "dashboard session ended" } else { "access revoked" }));
                close_signal.notify_one();
                break;
            }
            changed = shutdown_rx.changed() => {
                if changed.is_ok() && *shutdown_rx.borrow() {
                    pending_codex_usage = None;
                    revoked_token.cancel();
                    *close_code.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some((1012, "gateway shutting down"));
                    close_signal.notify_one();
                    break;
                }
            }
            usage_done = async {
                match pending_codex_usage.as_mut() {
                    Some((_, fut)) => fut.await,
                    None => std::future::pending().await,
                }
            } => {
                let Some((req_id, _)) = pending_codex_usage.take() else { continue; };
                let (sid, mut reply) = usage_done;
                if let Err(code) = crate::dashboard_session::session_admits_now(&mut session_watch, &state).await {
                    revoked_token.cancel();
                    server.cancel_active_turns();
                    *close_code.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some((code, if code == WS_CLOSE_SESSION_ENDED { "dashboard session ended" } else { "access revoked" }));
                    close_signal.notify_one();
                    break;
                }
                if *shutdown_rx.borrow() {
                    revoked_token.cancel();
                    *close_code.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some((1012, "gateway shutting down"));
                    close_signal.notify_one();
                    break;
                }
                if !server.has_gateway_session(&sid).await
                    || turn_hub.operator_running_turn(&sid).is_some()
                {
                    reply = crate::api_codex_usage::unavailable(1, "route_unavailable");
                }
                if wire_tx.send(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": reply,
                }).to_string()).await.is_err() {
                    break;
                }
            }
            event = events.recv(), if operator_cutover => {
                if let Ok(event) = event
                    && let Some(sid) = event["session_id"].as_str()
                {
                    let frame = match event["type"].as_str() {
                        Some("message") if event["source"] == "api" && event["chat_transport"] == "acp" => serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "_zeroclaw/session/message",
                            "params": {"sessionId": sid, "content": event["content"]},
                        }),
                        Some("session_title") => serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "_zeroclaw/session/title",
                            "params": {"sessionId": sid},
                        }),
                        _ => continue,
                    };
                    if server.has_gateway_session(sid).await
                        && crate::dashboard_session::session_admits_now(&mut session_watch, &state).await.is_ok()
                        && wire_tx.send(frame.to_string()).await.is_err()
                    {
                        break;
                    }
                }
            }
            maybe_msg = receiver.next() => {
                let Some(message) = maybe_msg else { break; };
                let text = match message {
                    Ok(Message::Text(text)) => text.to_string(),
                    Ok(Message::Binary(bytes)) => match String::from_utf8(bytes.to_vec()) {
                        Ok(text) => text,
                        Err(e) => {
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                                "ACP WebSocket received non-UTF-8 binary frame"
                            );
                            continue;
                        }
                    },
                    Ok(Message::Close(_)) => break,
                    Ok(Message::Ping(_) | Message::Pong(_)) => continue,
                    Err(e) => {
                        let msg = e.to_string();
                        if msg.contains("Connection reset without closing handshake")
                            || msg.contains("Connection closed normally")
                        {
                            ::zeroclaw_log::record!(
                                DEBUG,
                                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                                "ACP WebSocket closed without handshake"
                            );
                        } else {
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                                "ACP WebSocket receive error"
                            );
                        }
                        break;
                    }
                };

                if let Err(code) = crate::dashboard_session::session_admits_now(&mut session_watch, &state).await {
                    revoked_token.cancel();
                    server.cancel_active_turns();
                    *close_code.lock().unwrap_or_else(|e|e.into_inner()) = Some((code,"access revoked"));
                    break;
                }
                let parsed = serde_json::from_str::<serde_json::Value>(&text);
                if let Ok(reply) = &parsed
                    && (reply.get("result").is_some() || reply.get("error").is_some())
                    && let Some(id) = reply["id"].as_str()
                    && attached_sessions.keys().any(|sid| turn_hub.answer(sid,principal_id.as_deref(),id,reply)) {
                    continue;
                }
                // Intercept gateway-level turn coordination frames:
                // 1) `_zeroclaw/session/reattach` reattaches to an in-flight turn
                // 2) cancel, close and stop reach the principal's detached turn
                // 3) `session/prompt` acquires a `SessionActorQueue` permit & registers in `AcpTurnHub`
                if let Ok(parsed) = parsed
                    && let Some(method) = parsed.get("method").and_then(serde_json::Value::as_str)
                {
                    if let Some(recovery_session) = scoped.as_ref().and_then(|scope| scope.recovery_session.as_deref())
                        && (method == "session/new"
                            || (matches!(method, "session/load" | "session/resume")
                                && parsed["params"].get("sessionId").or_else(|| parsed["params"].get("session_id"))
                                    .and_then(serde_json::Value::as_str) != Some(recovery_session)))
                    {
                        if let Some(id) = parsed.get("id") {
                            let _ = wire_tx.send(serde_json::json!({
                                "jsonrpc":"2.0","id":id,
                                "error":{"code":FORBIDDEN,"message":"This connection reserved the conversation it is restoring"}
                            }).to_string()).await;
                        }
                        continue;
                    }
                    if matches!(method, "session/load" | "session/resume")
                        && parsed["jsonrpc"] == "2.0"
                        && let Some(sid) = parsed
                            .get("params")
                            .and_then(|p| p.get("sessionId").or_else(|| p.get("session_id")))
                            .and_then(serde_json::Value::as_str)
                        && let Some(origin) =
                            turn_hub.running_server(sid, principal_id.as_deref())
                        && !Arc::ptr_eq(&origin, &server)
                        && let Some(mut result) = server
                            .try_adopt_disconnected_session(&origin, sid)
                            .await
                    {
                        if method == "session/load" {
                            server.replay_loaded_session_history(sid).await;
                        }
                        if let Some(id) = parsed.get("id") {
                            // A busy agent cannot report its installed route here. The
                            // conversation still needs a fresh selection capability,
                            // even if the turn finishes before the reattach request.
                            if operator_cutover
                                && let Some(alias) = server.gateway_session_agent_alias(sid).await
                                && crate::chat_model::allowed(&state.pairing, auth_subject.as_deref(),
                                    session_watch.as_ref().is_some_and(SessionWatch::is_operator))
                                && let Some(agent) = state.config.read().agent(&alias)
                            {
                                result["_meta"]["zeroclaw"]["agentDefaultProvider"] =
                                    serde_json::json!(agent.model_provider);
                            }
                            server.write_rpc_result(id.clone(), result).await;
                        }
                        continue;
                    }
                    if method == "_zeroclaw/session/reattach" {
                        let req_id = parsed.get("id").cloned().unwrap_or(serde_json::Value::Null);
                        let sid = parsed
                            .get("params")
                            .and_then(|p| p.get("sessionId").or_else(||p.get("session_id")))
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        let params = &parsed["params"];
                        let cursor = params["turnId"]
                            .as_str()
                            .and_then(|id| uuid::Uuid::parse_str(id).ok())
                            .zip(params["afterSeq"].as_u64());
                        if !server.has_gateway_session(sid).await {
                            let _ = wire_tx.send(serde_json::json!({"jsonrpc":"2.0","id":req_id,"error":{"code":FORBIDDEN,"message":"Restore the session before reattaching"}}).to_string()).await;
                            continue;
                        }
                        let reader = attached_sessions.entry(sid.to_owned()).or_default();
                        let active_only = params["activeOnly"].as_bool().unwrap_or(false);
                        let accept_partial = params["acceptPartial"].as_bool().unwrap_or(false);
                        match turn_hub.reattach(sid, principal_id.as_deref(), cursor, active_only, accept_partial) {
                            Ok(Some(attachment)) => {
                                attachment.send_to_socket(sid, req_id, reader, &wire_tx, &server).await;
                            }
                            Ok(None) => {
                                let ack = serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "result": { "sessionId": sid, "inFlight": false, "replayed": 0 }
                                });
                                let _ = wire_tx.send(ack.to_string()).await;
                            }
                            Err(code) => {
                                let err = serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "error": { "code": code, "message": "Session cannot be reattached" }
                                });
                                let _ = wire_tx.send(err.to_string()).await;
                            }
                        }
                        continue;
                    }
                    if method == "_zeroclaw/session/codex_usage" {
                        let req_id = parsed.get("id").cloned().unwrap_or(serde_json::Value::Null);
                        if req_id.is_null() || parsed["jsonrpc"] != "2.0" {
                            let _ = wire_tx.send(serde_json::json!({
                                "jsonrpc":"2.0","id":req_id,
                                "error":{"code":INVALID_REQUEST,"message":"Codex usage check requires a JSON-RPC 2.0 request id"}
                            }).to_string()).await;
                            continue;
                        }
                        if let Some((old_id, _)) = pending_codex_usage.take() {
                            let _ = wire_tx.send(serde_json::json!({
                                "jsonrpc":"2.0","id":old_id,
                                "result":crate::api_codex_usage::unavailable(1, "unavailable")
                            }).to_string()).await;
                        }
                        let admin = scoped.is_none()
                            && session_watch
                                .as_ref()
                                .is_some_and(crate::dashboard_session::SessionWatch::is_operator);
                        if !crate::api_codex_usage::operator(&state.pairing, auth_subject.as_deref(), admin) {
                            let _ = wire_tx.send(serde_json::json!({
                                "jsonrpc":"2.0","id":req_id,
                                "result":crate::api_codex_usage::unavailable(1, "not_permitted")
                            }).to_string()).await;
                            continue;
                        }
                        let requested_sid = parsed
                            .get("params")
                            .and_then(|p| p.get("sessionId").or_else(|| p.get("session_id")))
                            .and_then(serde_json::Value::as_str)
                            .filter(|sid| turn_hub.operator_running_turn(sid).is_none())
                            .map(str::to_owned);
                        let snapshot = match requested_sid {
                            Some(ref sid) => {
                                server
                                    .inspect_idle_gateway_session(
                                        sid,
                                        |agent, alias, config_revision, alias_generation| {
                                            let (cfg, route) =
                                                crate::codex_usage_route::installed(agent)?;
                                            Some((
                                                sid.clone(),
                                                alias.to_owned(),
                                                cfg.clone(),
                                                route.to_owned(),
                                                config_revision,
                                                alias_generation,
                                            ))
                                        },
                                    )
                                    .await
                                    .flatten()
                            }
                            None => None,
                        };
                        let Some((sid, agent_alias, route_config, route, revision, generation)) =
                            snapshot
                        else {
                            let _ = wire_tx.send(serde_json::json!({
                                "jsonrpc":"2.0","id":req_id,
                                "result":crate::api_codex_usage::unavailable(1, "route_unavailable")
                            }).to_string()).await;
                            continue;
                        };
                        let Ok(reservation) = state.agent_lifecycle.reserve_admission(&agent_alias)
                        else {
                            let _ = wire_tx.send(serde_json::json!({
                                "jsonrpc":"2.0","id":req_id,
                                "result":crate::api_codex_usage::unavailable(1, "route_unavailable")
                            }).to_string()).await;
                            continue;
                        };
                        let usage_state = state.clone();
                        let usage_auth = auth_subject.clone();
                        let usage_lookup = Arc::clone(&codex_usage_lookup);
                        pending_codex_usage = Some((
                            req_id,
                            Box::pin(async move {
                                let _reservation = reservation;
                                let is_current = || {
                                    if usage_state.agent_lifecycle.alias_generation(&agent_alias)
                                        != generation
                                    {
                                        return false;
                                    }
                                    let published = usage_state.config.read();
                                    Some(published.revision()) == revision
                                        && published
                                            .agent(&agent_alias)
                                            .is_some_and(|agent| agent.enabled)
                                };
                                let is_operator = || {
                                    crate::api_codex_usage::operator(
                                        &usage_state.pairing,
                                        usage_auth.as_deref(),
                                        admin,
                                    )
                                };
                                let reply = crate::api_codex_usage::check(
                                    1,
                                    is_operator,
                                    || is_current().then_some((&route_config, route.as_str())),
                                    usage_lookup.as_ref(),
                                )
                                .await;
                                let final_reply = if !is_operator() {
                                    crate::api_codex_usage::unavailable(1, "not_permitted")
                                } else if !is_current() {
                                    crate::api_codex_usage::unavailable(1, "route_unavailable")
                                } else {
                                    reply
                                };
                                (sid, final_reply)
                            }),
                        ));
                        continue;
                    }
                    if matches!(method, "session/prompt" | "session/close" | "session/stop")
                        && let Some((old_id, _)) = pending_codex_usage.take()
                    {
                        let _ = wire_tx.send(serde_json::json!({
                            "jsonrpc":"2.0","id":old_id,
                            "result":crate::api_codex_usage::unavailable(1, "unavailable")
                        }).to_string()).await;
                    }
                    if method == "_zeroclaw/session/steer" && scoped.is_some() {
                        if let Some(id) = parsed.get("id") {
                            let _ = wire_tx.send(serde_json::json!({
                                "jsonrpc":"2.0","id":id,
                                "error":{"code":FORBIDDEN,"message":"Scoped chat does not support steering"}
                            }).to_string()).await;
                        }
                        continue;
                    }
                    if method == "_zeroclaw/session/steer"
                        && parsed["jsonrpc"] == "2.0"
                        && let Some(sid) = parsed["params"].get("sessionId").or_else(|| parsed["params"].get("session_id")).and_then(serde_json::Value::as_str)
                        && attached_sessions.contains_key(sid)
                        && server.has_gateway_session(sid).await
                        && let Some(owner) = turn_hub.running_server(sid, principal_id.as_deref())
                    {
                        let response = owner.gateway_steer(&parsed["params"], parsed["id"].clone()).await;
                        if parsed.get("id").is_some() {
                            let _ = wire_tx.send(serde_json::json!(response).to_string()).await;
                        }
                        continue;
                    }
                    if matches!(method, "session/cancel" | "session/close" | "session/stop")
                        && parsed["jsonrpc"] == "2.0"
                        && let Some(sid) = parsed
                            .get("params")
                            .and_then(|p| p.get("sessionId").or_else(||p.get("session_id")))
                            .and_then(serde_json::Value::as_str)
                        && server.has_gateway_session(sid).await
                    {
                        let cancelled = turn_hub.cancel_turn(sid, principal_id.as_deref());
                        if let Err(code) = cancelled {
                            if let Some(id) = parsed.get("id") {
                                let _ = wire_tx.send(serde_json::json!({
                                    "jsonrpc":"2.0","id":id,
                                    "error":{"code":code,"message":"Session belongs to another principal"}
                                }).to_string()).await;
                            }
                            continue;
                        }
                        if method != "session/cancel" && cancelled == Ok(true) {
                            // A replacement socket has its own server and lifecycle gate.
                            // The shared permit returns only after the origin commits and
                            // emits the terminal response. Keep other socket input flowing.
                            let queue = Arc::clone(&turn_hub.queue);
                            // A sender here would postpone input EOF and keep every
                            // other session alive while this one waits for its permit.
                            let accepted = server.accept_gateway_request(sid);
                            let wire = wire_tx.clone();
                            let sid = sid.to_owned();
                            zeroclaw_spawn::spawn!(async move {
                                match queue.acquire(&sid).await {
                                    Ok(_permit) => {
                                        accepted.dispatch_queued(&text).await;
                                    }
                                    Err(_) => {
                                        if let Some(id) = parsed.get("id") {
                                            let _ = wire.send(serde_json::json!({
                                                "jsonrpc":"2.0","id":id,
                                                "error":{"code":SESSION_BUSY,"message":"Session is still busy"}
                                            }).to_string()).await;
                                        }
                                    }
                                }
                            });
                            continue;
                        }
                    }
                    if method == "session/prompt"
                        && let Some(sid) = parsed
                            .get("params")
                            .and_then(|p| p.get("sessionId").or_else(||p.get("session_id")))
                            .and_then(serde_json::Value::as_str)
                    {
                        let req_id = parsed.get("id").cloned().unwrap_or(serde_json::Value::Null);
                        if req_id.is_null() || parsed["jsonrpc"] != "2.0" {
                            let _ = wire_tx.send(serde_json::json!({
                                "jsonrpc":"2.0","id":req_id,
                                "error":{"code":INVALID_REQUEST,"message":"Prompt requires a JSON-RPC 2.0 request id"}
                            }).to_string()).await;
                            continue;
                        }
                        if !server.has_gateway_session(sid).await {
                            // Keep the server's SESSION_NOT_FOUND response,
                            // without starting a hub turn on an unopened session.
                            let _ = wire_tx.send(serde_json::json!({
                                "jsonrpc":"2.0","id":req_id,
                                "error":{"code":SESSION_NOT_FOUND,"message":format!("Session not found: {sid}")}
                            }).to_string()).await;
                            continue;
                        }
                        let turn_cancel = revoked_token.child_token();
                        if turn_hub.start_turn(
                            sid, principal_id.clone(), turn_cancel.clone(), Arc::downgrade(&server),
                            scoped.as_ref().map(|scope| Arc::downgrade(&scope.socket.0)),
                        ).await.is_err() {
                            let _ = wire_tx.send(serde_json::json!({
                                "jsonrpc":"2.0","id":req_id,
                                "error":{"code":SESSION_BUSY,"message":format!("Session {sid} already has an operation in flight")}
                            }).to_string()).await;
                            continue;
                        }
                        attached_sessions.entry(sid.to_owned()).or_default();
                        let generation = turn_hub.queue.transcript_generation(sid);
                        let stale = local_generations.lock()
                            .unwrap_or_else(|e|e.into_inner())
                            .get(sid).copied().unwrap_or(0) != generation;
                        active_prompts.lock().unwrap_or_else(|e|e.into_inner())
                            .insert(req_id.to_string(),sid.to_owned());
                        let params = parsed["params"].clone();
                        let server = Arc::clone(&server);
                        let accepted = server.accept_gateway_request(sid);
                        zeroclaw_spawn::spawn!(async move {
                            let _accepted = accepted;
                            server.gateway_prompt(req_id,&params,turn_cancel,stale).await;
                        });
                        continue;
                    }
                }

                if input_tx.send(text).await.is_err() {
                    break;
                }
            }
        }
    }

    drop(pending_codex_usage);
    for reader in attached_sessions.into_values().flatten() {
        reader.abort();
    }
    close_signal.notify_one();
    server.mark_disconnected();
    drop(input_tx);
    drop(server);
    drop(wire_tx);
    let detached_place = scoped.as_ref().map(|scope| Arc::clone(&scope.socket.0));
    drop(scoped);
    zeroclaw_spawn::spawn!(async move {
        // A detached turn still holds its sign-in and account budget.
        let _place = detached_place;
        drain_detached_acp(
            server_task,
            output_bridge,
            session_lost(&mut session_watch, &state),
            shutdown_rx,
            revoked_token,
        )
        .await;
    });
    let _ = output_task.await;
    ::zeroclaw_log::record!(
        DEBUG,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
        "ACP WebSocket disconnected"
    );
}

/// Both the server and its output bridge may outlive the socket. The server
/// waits for accepted prompts, so watch for revocation throughout both waits.
async fn drain_detached_acp(
    server_task: impl Future,
    output_bridge: impl Future,
    access_lost: impl Future<Output = u16>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    revoked_token: CancellationToken,
) {
    let drain = async {
        let _ = server_task.await;
        let _ = output_bridge.await;
    };
    tokio::pin!(drain);
    if !revoked_token.is_cancelled() {
        tokio::select! {
            _ = &mut drain => return,
            _ = access_lost => revoked_token.cancel(),
            _ = shutdown_rx.wait_for(|shutdown| *shutdown) => revoked_token.cancel(),
        }
    }
    drain.await;
}

fn turn_metadata(sid: &str, turn_id: uuid::Uuid, seq: u64) -> serde_json::Value {
    serde_json::json!({"sessionId":sid,"turnId":turn_id.to_string(),"seq":seq})
}

async fn replay_payload(
    sid: &str,
    turn_id: uuid::Uuid,
    event: AcpTurnEventFrame,
    server: &AcpServer,
) -> String {
    if !event.is_terminal {
        return event.payload;
    }
    let mut response: serde_json::Value =
        serde_json::from_str(&event.payload).expect("hub stores encoded JSON");
    // Re-stamp rather than replay: the route or the caller's operator standing
    // may have changed since the originating turn completed.
    if response
        .get("result")
        .is_some_and(serde_json::Value::is_object)
    {
        restamp_operator_route(server, sid, &mut response["result"]).await;
    } else if let Some(error) = response
        .get_mut("error")
        .and_then(serde_json::Value::as_object_mut)
    {
        let mut data = error
            .remove("data")
            .unwrap_or_else(|| serde_json::json!({}));
        if data.is_object() {
            restamp_operator_route(server, sid, &mut data).await;
        }
        // Stripping the fields can empty `data`; leave it off as the live error does.
        if data.as_object().is_none_or(|data| !data.is_empty()) {
            error.insert("data".to_owned(), data);
        }
    }
    serde_json::json!({
        "jsonrpc":"2.0",
        "method":"_zeroclaw/turn_complete",
        "params":{
            "sessionId":sid,
            "result":response["result"],
            "error":response["error"],
            "_meta":{"zeroclawTurn":turn_metadata(sid, turn_id, event.seq)},
        }
    })
    .to_string()
}

/// Replace the replayed operator route fields in `_meta.zeroclaw` with
/// `server`'s own, dropping the containers if that leaves them empty.
async fn restamp_operator_route(server: &AcpServer, sid: &str, body: &mut serde_json::Value) {
    if let Some(body) = body.as_object_mut()
        && let Some(meta) = body
            .get_mut("_meta")
            .and_then(serde_json::Value::as_object_mut)
        && let Some(zeroclaw) = meta
            .get_mut("zeroclaw")
            .and_then(serde_json::Value::as_object_mut)
    {
        let usage = zeroclaw.remove("codexUsageAvailable");
        let route = zeroclaw.remove("activeRoute");
        if (usage.is_some() || route.is_some()) && zeroclaw.is_empty() {
            meta.remove("zeroclaw");
            if meta.is_empty() {
                body.remove("_meta");
            }
        }
    }
    server.stamp_operator_route(sid, body).await;
}

fn extract_ws_token<'a>(headers: &'a HeaderMap, query_token: Option<&'a str>) -> Option<&'a str> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|auth| auth.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .or_else(|| {
            headers
                .get(axum::http::header::SEC_WEBSOCKET_PROTOCOL)
                .and_then(|v| v.to_str().ok())
                .and_then(|protocols| {
                    protocols
                        .split(',')
                        .map(str::trim)
                        .find_map(|p| p.strip_prefix("bearer."))
                })
                .filter(|token| !token.is_empty())
        })
        .or_else(|| query_token.filter(|token| !token.is_empty()))
}

#[cfg(test)]
mod tests {
    //! Front-door proof for the gateway ACP surface.
    //!
    //! The `session/new` unit tests in `zeroclaw-channels` call
    //! `handle_session_new` directly; they prove the shared handler but cross
    //! neither user boundary. This test drives the *real* `/acp` WebSocket
    //! route: it boots the full gateway via `run_gateway` (so the request
    //! passes through the axum router, the pairing/subprotocol middleware in
    //! `handle_ws_acp`, the `on_upgrade` bridge, and `run_messages`), then
    //! connects a real WebSocket client and issues `session/new` with an
    //! omitted `cwd`. It asserts the returned `workspaceDir` is exactly the
    //! per-agent workspace — the behavior this PR introduces — rather than the
    //! daemon process CWD.

    use futures_util::{SinkExt, StreamExt};
    use std::sync::Arc;
    use tokio_tungstenite::tungstenite::Message;

    #[tokio::test]
    async fn detached_prompt_is_cancelled_on_session_loss_or_shutdown_before_server_exit() {
        for shutdown in [false, true] {
            let revoked = super::CancellationToken::new();
            let prompt = revoked.child_token();
            let (sign_out, lost) = tokio::sync::oneshot::channel();
            let (stop, shutdown_rx) = tokio::sync::watch::channel(false);
            let (finish, bridge) = tokio::sync::oneshot::channel();
            let drain = super::drain_detached_acp(
                prompt.cancelled(),
                bridge,
                async { lost.await.unwrap() },
                shutdown_rx,
                revoked,
            );
            tokio::pin!(drain);
            assert!(futures_util::poll!(&mut drain).is_pending());
            assert!(
                !prompt.is_cancelled(),
                "disconnect alone should allow reattachment"
            );
            if shutdown {
                stop.send(true).unwrap();
            } else {
                sign_out.send(super::WS_CLOSE_SESSION_ENDED).unwrap();
            }
            assert!(
                futures_util::poll!(&mut drain).is_pending(),
                "must drain the bridge"
            );
            assert!(
                prompt.is_cancelled(),
                "server is still waiting on the prompt"
            );
            finish.send(()).unwrap();
            drain.await;
        }
    }

    /// On-disk-equivalent of the channels-crate `make_test_config`: a fake
    /// `anthropic.default` provider (model name only, no key — agent
    /// construction is offline) and one dispatchable agent `test-agent`, with
    /// `config_path` pinned so `agent_workspace_dir` resolves under the temp
    /// install root. Pairing is disabled so the WS client needs no token.
    fn front_door_config(install_root: &std::path::Path) -> zeroclaw_config::schema::Config {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, AnthropicModelProviderConfig, Config, ModelProviderConfig,
            RiskProfileConfig, RuntimeProfileConfig,
        };

        let mut cfg = Config {
            data_dir: install_root.join("data"),
            config_path: install_root.join("config.toml"),
            ..Config::default()
        };
        cfg.gateway.require_pairing = false;
        cfg.providers.models.anthropic.insert(
            "default".to_string(),
            AnthropicModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("claude-haiku-4-5".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        cfg.risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());
        cfg.runtime_profiles
            .insert("default".to_string(), RuntimeProfileConfig::default());
        cfg.agents.insert(
            "test-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "anthropic.default".into(),
                risk_profile: "default".into(),
                runtime_profile: "default".into(),
                ..Default::default()
            },
        );
        cfg
    }

    #[tokio::test]
    async fn acp_ws_front_door_omitted_cwd_uses_agent_workspace() {
        check_acp_front_door(false).await;
    }

    #[tokio::test]
    async fn acp_ws_cutover_restores_legacy_dashboard_session() {
        check_acp_front_door(true).await;
    }

    async fn check_acp_front_door(cutover: bool) {
        // `run_gateway` binds the process-global pricing config handle.
        let _pricing_binding = crate::PRICING_BINDING_TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let install_root = tmp.path();
        let mut cfg = front_door_config(install_root);
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        cfg.gateway.acp_webchat_cutover = cutover;
        let web_dist = tmp.path().join("web-dist");
        std::fs::create_dir_all(&web_dist).unwrap();
        std::fs::write(
            web_dist.join("index.html"),
            "<!doctype html><html><head></head><body>dashboard</body></html>",
        )
        .unwrap();
        cfg.gateway.web_dist_dir = Some(web_dist.display().to_string());
        let provider = if cutover {
            use wiremock::matchers::{body_string_contains, method};
            use wiremock::{Mock, MockServer, ResponseTemplate};
            use zeroclaw_config::schema::{CustomModelProviderConfig, ModelProviderConfig};
            let provider = MockServer::start().await;
            cfg.gateway.session_titles = true;
            for (pattern, answer, priority) in [
                ("You label conversations", "Postgres migration", 1),
                ("Plan a Postgres migration", "Start with a backup.", 2),
            ] {
                Mock::given(method("POST"))
                    .and(body_string_contains(pattern))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "choices": [{"message":{"role":"assistant","content":answer},"finish_reason":"stop"}]
                    })))
                    .with_priority(priority)
                    .mount(&provider)
                    .await;
            }
            Mock::given(method("POST"))
                .and(body_string_contains("Wait for cancellation"))
                .respond_with(
                    ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(45)),
                )
                .mount(&provider)
                .await;
            cfg.providers.models.custom.insert(
                "cutover-test".into(),
                CustomModelProviderConfig {
                    base: ModelProviderConfig {
                        uri: Some(format!("{}/v1", provider.uri())),
                        api_key: Some("fixture-key".into()),
                        model: Some("fixture-model".into()),
                        ..Default::default()
                    },
                },
            );
            cfg.agents.get_mut("test-agent").unwrap().model_provider = "custom.cutover-test".into();
            cfg.memory.backend = "none".into();
            cfg.memory.auto_save = false;
            use zeroclaw_api::model_provider::ChatMessage;
            cfg.channels.session_backend = "sqlite".into();
            let legacy = zeroclaw_infra::make_session_backend(&cfg.data_dir, "sqlite").unwrap();
            legacy
                .append("gw_team_alpha", &ChatMessage::user("legacy question"))
                .unwrap();
            legacy
                .append("gw_team_alpha", &ChatMessage::assistant("legacy answer"))
                .unwrap();
            legacy
                .set_session_agent_alias("gw_team_alpha", "test-agent")
                .unwrap();
            legacy
                .append("telegram_bot_42", &ChatMessage::user("channel question"))
                .unwrap();
            legacy
                .set_session_agent_alias("telegram_bot_42", "test-agent")
                .unwrap();
            Some(provider)
        } else {
            None
        };
        let expected_ws = cfg
            .agent_workspace_dir("test-agent")
            .to_string_lossy()
            .into_owned();

        // Reserve an ephemeral port, then hand it to the gateway.
        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
        let (reload_tx, _reload_rx) = tokio::sync::watch::channel(false);
        let reload_controls = zeroclaw_runtime::daemon::GatewayReloadControls::standalone(
            shutdown_tx.clone(),
            reload_tx,
        );

        let server = zeroclaw_spawn::spawn!(crate::run_gateway(
            "127.0.0.1",
            port,
            cfg,
            None,
            Some(reload_controls),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ));

        // Wait until the gateway is accepting TCP connections.
        let addr = format!("127.0.0.1:{port}");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if tokio::net::TcpStream::connect(&addr).await.is_ok() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("gateway should accept connections");

        let dashboard = reqwest::get(format!("http://{addr}/chat"))
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(
            dashboard.contains(r#"<meta name="zeroclaw-chat-transport" content="acp">"#),
            cutover,
            "served dashboard must select the transport mounted by the gateway",
        );
        let health: serde_json::Value = reqwest::get(format!("http://{addr}/health"))
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            health["chat_transport"],
            if cutover { "acp" } else { "legacy" }
        );

        let url = format!("ws://127.0.0.1:{port}/acp");
        if cutover {
            let legacy =
                tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws/chat")).await;
            assert!(
                matches!(
                    legacy,
                    Err(tokio_tungstenite::tungstenite::Error::Http(ref resp))
                        if resp.status() == axum::http::StatusCode::GONE
                ),
                "legacy /ws/chat must return 410 Gone when acp_webchat_cutover is enabled"
            );
        }
        let (mut ws, _resp) = tokio_tungstenite::connect_async(&url)
            .await
            .expect("WebSocket upgrade on /acp should succeed");

        ws.send(Message::Text(
            serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let req = if cutover {
            serde_json::json!({
                "jsonrpc":"2.0","id":2,"method":"session/load",
                "params":{"sessionId":"team_alpha"}
            })
        } else {
            serde_json::json!({
                "jsonrpc":"2.0","id":2,"method":"session/new",
                "params":{"agentAlias":"test-agent"}
            })
        };
        ws.send(Message::Text(req.to_string().into()))
            .await
            .unwrap();

        let mut replay = Vec::new();
        let workspace_dir = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(msg) = ws.next().await {
                let text = match msg {
                    Ok(Message::Text(t)) => t.to_string(),
                    Ok(_) => continue,
                    Err(e) => panic!("WebSocket read error: {e}"),
                };
                let value: serde_json::Value = match serde_json::from_str(&text) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if value.get("id").and_then(|i| i.as_i64()) == Some(2) {
                    if let Some(err) = value.get("error") {
                        panic!("session request returned an error: {err}");
                    }
                    assert!(value.get("result").is_some());
                    // Without pairing no caller is the operator.
                    for field in ["codexUsageAvailable", "activeRoute"] {
                        assert!(
                            value["result"]["_meta"]["zeroclaw"].get(field).is_none(),
                            "{value}"
                        );
                    }
                    return value["result"]["workspaceDir"].as_str().map(String::from);
                }
                if value["method"] == "session/update"
                    && value["params"]["sessionId"] == "team_alpha"
                    && let Some(text) = value["params"]["update"]["content"]["text"].as_str()
                {
                    replay.push(text.to_owned());
                }
            }
            panic!("ACP socket closed before the session response");
        })
        .await
        .expect("session response should arrive before timeout");

        if cutover {
            let client = reqwest::Client::new();
            let sessions_url = format!("http://127.0.0.1:{port}/api/sessions");
            let session_url = format!("{sessions_url}/team_alpha");
            let legacy_url = format!("{sessions_url}/gw_team_alpha");
            let channel_history = format!("{sessions_url}/telegram_bot_42/messages");
            let history: serde_json::Value = client
                .get(format!("{session_url}/messages"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(history["messages"][1]["content"], "legacy answer");
            assert_eq!(
                get_json(&client, &format!("{legacy_url}/messages")).await["messages"],
                history["messages"]
            );
            client
                .put(&legacy_url)
                .json(&serde_json::json!({"name":"Restored chat"}))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            let list: serde_json::Value = client
                .get(&sessions_url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let sessions = list["sessions"].as_array().unwrap();
            assert_eq!(sessions.len(), 2);
            let imported = sessions
                .iter()
                .find(|s| s["session_id"] == "team_alpha")
                .unwrap();
            assert_eq!(imported["session_key"], "gw_team_alpha");
            assert_eq!(imported.get("channel_id"), Some(&serde_json::Value::Null));
            assert_eq!(imported["name"], "Restored chat");
            assert!(
                sessions
                    .iter()
                    .any(|s| s["session_key"] == "telegram_bot_42")
            );
            assert_eq!(
                get_json(&client, &channel_history).await["messages"][0]["content"],
                "channel question"
            );
            client
                .post(&channel_history)
                .json(&serde_json::json!({"content":"channel notification"}))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            assert_eq!(
                get_json(&client, &channel_history).await["messages"][1]["content"],
                "channel notification"
            );

            let appended = client
                .post(format!("{sessions_url}/gw_team_alpha/messages"))
                .json(&serde_json::json!({"content":"REST notification"}))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap();
            assert_eq!(appended["session_id"], "team_alpha");
            assert_eq!(appended["message"]["content"], "REST notification");
            let pushed = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    let Message::Text(frame) = ws.next().await.unwrap().unwrap() else {
                        continue;
                    };
                    let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
                    if frame["method"] == "_zeroclaw/session/message" {
                        break frame;
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(pushed["params"]["content"], "REST notification");
            let history = get_json(&client, &format!("{session_url}/messages")).await;
            assert_eq!(history["messages"][2]["content"], "REST notification");
            let state_url = format!("{sessions_url}/gw_team_alpha/state");
            assert_eq!(get_json(&client, &state_url).await["state"], "idle");

            let provider = provider.as_ref().unwrap();
            for (request_id, delete) in [(3, false), (4, true)] {
                let prior = provider.received_requests().await.unwrap().len();
                ws.send(Message::Text(serde_json::json!({
                    "jsonrpc":"2.0", "id": request_id, "method":"session/prompt",
                    "params": {"sessionId":"team_alpha", "prompt":[{"type":"text", "text":"Wait for cancellation"}]},
                }).to_string().into())).await.unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while provider.received_requests().await.unwrap().len() <= prior {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                })
                .await
                .expect("turn should reach the stalled provider");
                let status = get_json(&client, &state_url).await;
                assert_eq!(status["state"], "running");
                assert!(status["turn_id"].is_string());
                assert!(status["turn_started_at"].is_string());
                let running = get_json(&client, &format!("{sessions_url}/running")).await;
                assert_eq!(running["busy"], true);
                assert_eq!(running["sessions"][0]["session_id"], "team_alpha");
                assert_eq!(
                    get_json(
                        &client,
                        &format!("{sessions_url}/running?activity_only=true")
                    )
                    .await["busy"],
                    true
                );

                if delete {
                    let deleted = client
                        .delete(format!("{sessions_url}/gw_team_alpha"))
                        .timeout(std::time::Duration::from_secs(3))
                        .send()
                        .await
                        .unwrap()
                        .error_for_status()
                        .unwrap()
                        .json::<serde_json::Value>()
                        .await
                        .unwrap();
                    assert_eq!(deleted["deleted"], true);
                } else {
                    let aborted = client
                        .post(format!("{session_url}/abort"))
                        .send()
                        .await
                        .unwrap()
                        .error_for_status()
                        .unwrap()
                        .json::<serde_json::Value>()
                        .await
                        .unwrap();
                    assert_eq!(aborted["status"], "aborted");
                }
                let result = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    loop {
                        let Message::Text(frame) = ws.next().await.unwrap().unwrap() else {
                            continue;
                        };
                        let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
                        if frame["id"] == request_id {
                            break frame;
                        }
                    }
                })
                .await
                .unwrap();
                assert_eq!(result["result"]["stopReason"], "cancelled", "{result}");
                let running = get_json(&client, &format!("{sessions_url}/running")).await;
                assert_eq!(running["busy"], false);
                assert_eq!(running["sessions"], serde_json::json!([]));
                assert_eq!(
                    get_json(
                        &client,
                        &format!("{sessions_url}/running?activity_only=true")
                    )
                    .await["busy"],
                    false
                );
            }
            let response = client.get(&state_url).send().await.unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
            let list: serde_json::Value = client
                .get(&sessions_url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let sessions = list["sessions"].as_array().unwrap();
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0]["session_key"], "telegram_bot_42");
            let legacy =
                zeroclaw_infra::make_session_backend(&install_root.join("data"), "sqlite").unwrap();
            assert!(!legacy.session_exists("gw_team_alpha"));

            // A new conversation uses the same post-turn titler as legacy WebChat.
            ws.send(Message::Text(
                serde_json::json!({
                    "jsonrpc":"2.0", "id":5, "method":"session/new",
                    "params":{"interactionSurface":"webchat", "agentAlias":"test-agent"},
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let sid = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let Message::Text(frame) = ws.next().await.unwrap().unwrap() else {
                        continue;
                    };
                    let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
                    if frame["id"] == 5 {
                        assert!(frame.get("error").is_none(), "{frame}");
                        break frame["result"]["sessionId"].as_str().unwrap().to_owned();
                    }
                }
            })
            .await
            .unwrap();
            ws.send(Message::Text(serde_json::json!({
                "jsonrpc":"2.0", "id":6, "method":"session/prompt",
                "params":{"sessionId":sid, "prompt":[{"type":"text","text":"Plan a Postgres migration for billing"}]},
            }).to_string().into())).await.unwrap();
            let mut completed = false;
            let mut titled = false;
            let _ = tokio::time::timeout(std::time::Duration::from_secs(8), async {
                while !completed || !titled {
                    let Message::Text(frame) = ws.next().await.unwrap().unwrap() else {
                        continue;
                    };
                    let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
                    if frame["id"] == 6 {
                        assert_eq!(frame["result"]["stopReason"], "end_turn", "{frame}");
                        completed = true;
                    } else if frame["method"] == "_zeroclaw/session/title" {
                        assert_eq!(frame["params"], serde_json::json!({"sessionId":sid}));
                        titled = true;
                    }
                }
            })
            .await;
            assert!(completed, "new WebChat turn never completed");
            let list = get_json(&client, &sessions_url).await;
            let chat = list["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["session_id"] == sid)
                .unwrap();
            assert_eq!(chat["title"], "Postgres migration", "{chat}");
            assert!(chat["name"].is_null());
            assert!(
                titled,
                "the connected picker should receive a title refresh"
            );
        }
        shutdown_tx.send(true).ok();
        server.abort();

        if cutover {
            assert_eq!(replay, ["legacy question", "legacy answer"]);
            return;
        }
        assert_eq!(
            workspace_dir.as_deref(),
            Some(expected_ws.as_str()),
            "omitted-cwd session/new over the real /acp WebSocket route must \
             return the per-agent workspace, not the daemon CWD"
        );
    }

    async fn get_json(client: &reqwest::Client, url: &str) -> serde_json::Value {
        client
            .get(url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn acp_turn_hub_replays_missed_tool_calls_and_final_response_without_duplicates() {
        let queue = Arc::new(zeroclaw_infra::session_queue::SessionActorQueue::new(
            4, 10, 60,
        ));
        let hub = Arc::new(super::AcpTurnHub::new(queue.clone()));
        let cancel = tokio_util::sync::CancellationToken::new();

        hub.start_turn(
            "sess-reload",
            Some("alice".into()),
            cancel,
            std::sync::Weak::new(),
            None,
        )
        .await
        .expect("first turn must acquire permit");

        // The operator's choice goes to the originating socket only. Neither
        // its metadata nor a sequence gap belongs in another socket's replay.
        assert!(hub.record_frame(
            "sess-reload",
            serde_json::json!({"method":"_zeroclaw/session/model_selected",
                "params":{"_meta":{"zeroclaw":{"activeRoute":{"agentDefaultProvider":"custom.first"}}}}}).to_string(),
            false
        ).is_none());
        // Emit 3 tool calls + partial output before the client reloads.
        assert_eq!(
            hub.record_frame(
                "sess-reload",
                serde_json::json!({"data":"tool_call:1"}).to_string(),
                false
            )
            .map(|f| f.seq),
            Some(1)
        );
        assert_eq!(
            hub.record_frame(
                "sess-reload",
                serde_json::json!({"data":"tool_result:1"}).to_string(),
                false
            )
            .map(|f| f.seq),
            Some(2)
        );
        assert_eq!(
            hub.record_frame(
                "sess-reload",
                serde_json::json!({"data":"tool_call:2"}).to_string(),
                false
            )
            .map(|f| f.seq),
            Some(3)
        );

        // Client reloads and reattaches after seq=1 (saw tool_call:1 before reload).
        let turn_id = hub
            .reattach("sess-reload", Some("alice"), None, false, false)
            .unwrap()
            .unwrap()
            .turn_id;
        let mut attached = hub
            .reattach(
                "sess-reload",
                Some("alice"),
                Some((turn_id, 1)),
                false,
                false,
            )
            .expect("owner reattach must succeed")
            .expect("turn is still active");
        assert!(!attached.completed);
        let mut observed: Vec<String> = attached
            .replay
            .iter()
            .map(|e| {
                serde_json::from_str::<serde_json::Value>(&e.payload).unwrap()["data"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        let mut last_seq = attached.replay.last().map_or(1, |e| e.seq);

        // Turn continues live after reload with another tool call and terminal response.
        assert_eq!(
            hub.record_frame(
                "sess-reload",
                serde_json::json!({"data":"tool_result:2"}).to_string(),
                false
            )
            .map(|f| f.seq),
            Some(4)
        );
        assert_eq!(
            hub.record_frame(
                "sess-reload",
                serde_json::json!({"data":"final_response"}).to_string(),
                true
            )
            .map(|f| f.seq),
            Some(5)
        );
        hub.finish_turn("sess-reload");

        while let Ok(ev) = attached.live.recv().await {
            if ev.seq <= last_seq {
                continue;
            }
            last_seq = ev.seq;
            observed.push(
                serde_json::from_str::<serde_json::Value>(&ev.payload).unwrap()["data"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
            if ev.is_terminal {
                break;
            }
        }

        assert_eq!(
            observed,
            [
                "tool_result:1",
                "tool_call:2",
                "tool_result:2",
                "final_response"
            ],
            "reattach must replay missed frames in exact order with zero duplicates"
        );
        assert!(
            hub.reattach("sess-reload", Some("alice"), None, false, false)
                .unwrap()
                .is_some_and(|a| a.completed),
            "terminal replay must survive completion"
        );
    }

    #[tokio::test]
    async fn reattach_retry_delivers_live_frames_once_only_to_non_origin_reader() {
        let queue = Arc::new(zeroclaw_infra::session_queue::SessionActorQueue::new(
            4, 10, 60,
        ));
        let hub = super::AcpTurnHub::new(queue);
        let origin = Arc::new(super::AcpServer::new(
            Default::default(),
            Default::default(),
        ));
        let observer = Arc::new(super::AcpServer::new(
            Default::default(),
            Default::default(),
        ));
        let sid = "reattach-retry";
        hub.start_turn(sid, None, Default::default(), Arc::downgrade(&origin), None)
            .await
            .unwrap();
        hub.record_frame(sid, serde_json::json!({"data": "first"}).to_string(), false)
            .unwrap();

        let turn_id = hub
            .reattach(sid, None, None, false, false)
            .unwrap()
            .unwrap()
            .turn_id;
        let attach_twice = async |server: &Arc<super::AcpServer>| {
            let (tx, mut rx) = tokio::sync::mpsc::channel(16);
            let mut reader = None;
            for cursor in [0, 1] {
                let attachment = hub
                    .reattach(sid, None, Some((turn_id, cursor)), false, false)
                    .unwrap()
                    .unwrap();
                attachment
                    .send_to_socket(sid, cursor.into(), &mut reader, &tx, server)
                    .await;
                let ack: serde_json::Value =
                    serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
                assert_eq!(ack["result"]["replayed"], 1 - cursor);
                if cursor == 0 {
                    let replay: serde_json::Value =
                        serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
                    assert_eq!(replay["data"], "first");
                }
            }
            rx
        };
        let mut origin_wire = attach_twice(&origin).await;
        let mut observer_wire = attach_twice(&observer).await;

        hub.record_frame(
            sid,
            serde_json::json!({"data": "second"}).to_string(),
            false,
        )
        .unwrap();
        hub.record_frame(
            sid,
            serde_json::json!({"id": 42, "result": {}}).to_string(),
            true,
        )
        .unwrap();
        assert!(
            origin_wire.recv().await.is_none(),
            "origin already has the direct output bridge"
        );
        let update: serde_json::Value =
            serde_json::from_str(&observer_wire.recv().await.unwrap()).unwrap();
        assert_eq!(update["data"], "second");
        let terminal: serde_json::Value =
            serde_json::from_str(&observer_wire.recv().await.unwrap()).unwrap();
        assert_eq!(terminal["method"], "_zeroclaw/turn_complete");
        assert!(
            observer_wire.recv().await.is_none(),
            "old reader must not send duplicates"
        );
    }

    #[tokio::test]
    async fn reattach_replays_and_streams_a_new_turn_with_an_old_cursor() {
        let queue = Arc::new(zeroclaw_infra::session_queue::SessionActorQueue::new(
            4, 5, 60,
        ));
        let hub = Arc::new(super::AcpTurnHub::new(queue));
        let observer = Arc::new(super::AcpServer::new(
            Default::default(),
            Default::default(),
        ));
        let sid = "next-turn";
        hub.start_turn(sid, None, Default::default(), std::sync::Weak::new(), None)
            .await
            .unwrap();
        let previous_id = hub
            .reattach(sid, None, None, false, false)
            .unwrap()
            .unwrap()
            .turn_id;
        hub.finish_turn(sid);
        hub.start_turn(sid, None, Default::default(), std::sync::Weak::new(), None)
            .await
            .unwrap();
        hub.record_frame(
            sid,
            serde_json::json!({"data": "first chunk"}).to_string(),
            false,
        )
        .unwrap();

        let attachment = hub
            .reattach(sid, None, Some((previous_id, 99)), false, false)
            .unwrap()
            .unwrap();
        assert_ne!(attachment.turn_id, previous_id);
        let (wire, mut rx) = tokio::sync::mpsc::channel(8);
        let mut reader = None;
        attachment
            .send_to_socket(sid, 1.into(), &mut reader, &wire, &observer)
            .await;
        hub.record_frame(
            sid,
            serde_json::json!({"result": {"stopReason": "end_turn"}}).to_string(),
            true,
        )
        .unwrap();
        let frames = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut frames = Vec::new();
            for _ in 0..3 {
                let value =
                    serde_json::from_str::<serde_json::Value>(&rx.recv().await.unwrap()).unwrap();
                frames.push(value);
            }
            frames
        })
        .await
        .unwrap();
        assert_eq!(frames[0]["result"]["replayed"], 1);
        assert_eq!(frames[1]["data"], "first chunk");
        assert_eq!(frames[2]["params"]["result"]["stopReason"], "end_turn");
        reader.unwrap().await.unwrap();
        hub.finish_turn(sid);
    }

    #[tokio::test]
    async fn acp_turn_hub_enforces_principal_isolation_and_allows_owner_cancel() {
        let queue = Arc::new(zeroclaw_infra::session_queue::SessionActorQueue::new(
            4, 10, 60,
        ));
        let hub = Arc::new(super::AcpTurnHub::new(queue.clone()));
        let cancel = tokio_util::sync::CancellationToken::new();

        hub.start_turn(
            "sess-scoped",
            Some("alice".into()),
            cancel.clone(),
            std::sync::Weak::new(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            hub.reattach("sess-scoped", Some("bob"), None, false, false)
                .err(),
            Some(zeroclaw_api::jsonrpc::error_codes::FORBIDDEN)
        );
        assert_eq!(
            hub.reattach("sess-scoped", None, None, false, false).err(),
            Some(zeroclaw_api::jsonrpc::error_codes::FORBIDDEN)
        );
        assert_eq!(
            hub.cancel_turn("sess-scoped", Some("bob")).err(),
            Some(zeroclaw_api::jsonrpc::error_codes::FORBIDDEN)
        );
        assert!(!cancel.is_cancelled());

        assert_eq!(hub.cancel_turn("sess-scoped", Some("alice")), Ok(true));
        assert!(cancel.is_cancelled());
        hub.finish_turn("sess-scoped");
    }

    #[tokio::test]
    async fn acp_turn_hub_uses_session_actor_queue_serialization() {
        let queue = Arc::new(zeroclaw_infra::session_queue::SessionActorQueue::new(
            4, 10, 60,
        ));
        let hub = Arc::new(super::AcpTurnHub::new(queue.clone()));

        hub.start_turn(
            "sess-serial",
            None,
            tokio_util::sync::CancellationToken::new(),
            std::sync::Weak::new(),
            None,
        )
        .await
        .unwrap();

        let err = hub
            .start_turn(
                "sess-serial",
                None,
                tokio_util::sync::CancellationToken::new(),
                std::sync::Weak::new(),
                None,
            )
            .await
            .expect_err("second concurrent turn on same session must be rejected without waiting");
        assert!(matches!(
            err,
            zeroclaw_infra::session_queue::SessionQueueError::Timeout { .. }
        ));

        hub.finish_turn("sess-serial");

        hub.start_turn(
            "sess-serial",
            None,
            tokio_util::sync::CancellationToken::new(),
            std::sync::Weak::new(),
            None,
        )
        .await
        .expect("after finish_turn releases permit, next turn must succeed");
        hub.finish_turn("sess-serial");
    }

    #[tokio::test]
    async fn acp_ws_rejects_unauthenticated_when_pairing_required() {
        let _pricing_binding = crate::PRICING_BINDING_TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = front_door_config(tmp.path());
        cfg.gateway.require_pairing = true;
        std::fs::create_dir_all(&cfg.data_dir).unwrap();

        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
        let (reload_tx, _reload_rx) = tokio::sync::watch::channel(false);
        let reload_controls = zeroclaw_runtime::daemon::GatewayReloadControls::standalone(
            shutdown_tx.clone(),
            reload_tx,
        );

        let server = zeroclaw_spawn::spawn!(crate::run_gateway(
            "127.0.0.1",
            port,
            cfg,
            None,
            Some(reload_controls),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ));

        let addr = format!("127.0.0.1:{port}");
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if tokio::net::TcpStream::connect(&addr).await.is_ok() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("gateway should accept connections");

        let resp = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/acp")).await;
        assert!(
            matches!(
                resp,
                Err(tokio_tungstenite::tungstenite::Error::Http(ref http))
                    if http.status() == axum::http::StatusCode::UNAUTHORIZED
            ),
            "unauthenticated /acp upgrade must return 401 when pairing is required"
        );

        shutdown_tx.send(true).ok();
        server.abort();
    }

    #[tokio::test]
    async fn acp_ws_graceful_shutdown_closes_idle_socket() {
        let _pricing_binding = crate::PRICING_BINDING_TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let cfg = front_door_config(tmp.path());
        std::fs::create_dir_all(&cfg.data_dir).unwrap();

        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
        let (reload_tx, _reload_rx) = tokio::sync::watch::channel(false);
        let reload_controls = zeroclaw_runtime::daemon::GatewayReloadControls::standalone(
            shutdown_tx.clone(),
            reload_tx,
        );

        let server = zeroclaw_spawn::spawn!(crate::run_gateway(
            "127.0.0.1",
            port,
            cfg,
            None,
            Some(reload_controls),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ));

        let addr = format!("127.0.0.1:{port}");
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if tokio::net::TcpStream::connect(&addr).await.is_ok() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("gateway should accept connections");

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/acp"))
            .await
            .expect("WS upgrade should succeed");

        shutdown_tx.send(true).ok();

        let closed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(frame) = ws.next().await {
                if matches!(frame, Ok(Message::Close(_)) | Err(_)) {
                    return true;
                }
            }
            true
        })
        .await
        .expect("idle /acp socket should close promptly on graceful shutdown");
        assert!(closed);
        server.abort();
    }
}
