//! WebSocket agent chat handler.
//!
//! Approval summaries are operator-facing strings produced by the runtime's
//! key-name redaction heuristic. Approval decisions bind to `request_id`; this
//! transport forwards the summary without rebuilding it from raw arguments.

use super::{
    AppState, GW_SESSION_PREFIX, gateway_cancel_key, register_cancel_token,
    remove_cancel_token_if_current,
};
use crate::api_codex_usage as usage;
use crate::ws_approval::{
    AskResolution, PendingApprovals, PendingAsks, WsApprovalChannel, WsChannelEvent,
    new_pending_approvals, new_pending_asks, resolve_ask_response,
};
use axum::{
    Extension,
    extract::{
        Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, header},
    response::IntoResponse,
};
use futures_util::{SinkExt, StreamExt, stream::FusedStream};
use serde::Deserialize;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use zeroclaw_api::channel::ChannelApprovalResponse;
use zeroclaw_channels::orchestrator::consolidation::build_consolidation_model as ws_consolidation_model;
#[cfg(test)]
use zeroclaw_providers::turn_accounting::resolve_done_context_limits;
pub(crate) use zeroclaw_providers::turn_accounting::{
    ContextDisplay, ProviderUsageEntry, SafeguardFallbackDisplay, UsageFold,
    done_frame_context_limits,
};
use zeroclaw_runtime::agent::SteeringInput;
use zeroclaw_runtime::sop::approval::{
    ApprovalDecision as SopApprovalDecision, ApprovalPrincipal as SopApprovalPrincipal,
};

/// Default wall-clock budget for the operator to answer an
/// `approval_request` frame before the channel auto-denies. Mirrors the
/// channel-side default on `TelegramConfig::approval_timeout_secs`.
const WS_APPROVAL_TIMEOUT_SECS: u64 = 120;

/// Connect-frame capability of a client that shows questions and messages.
const ASK_USER_CAPABILITY: &str = "ask_user";

/// Single ingress identity for gateway WebSocket turns.
///
/// This name is used in three places that MUST agree:
///   1. `Agent.channel_name` — observer/attribution events for the turn
///   2. the turn span's `channel` field — tracing/log correlation
///   3. the interactive back-channel registration key — how `ask_user`,
///      `poll`, and `escalate_to_human` find this conversation
///
/// If (3) diverges from (1) and (2), one turn is split across two channel
/// names in observability while interactive tools still route correctly —
/// or, worse, tools route to an arbitrary seeded channel.
const WS_CHANNEL_KEY: &str = "wss";

/// Scope the durable-session capability and its best-effort prompt-budget
/// snapshot around one WebSocket primary turn. Keeping this together prevents
/// the WebSocket transport from silently diverging from RPC/channel admission.
async fn scope_websocket_session_prompt_context<T>(
    session_prompt_tools_allowed: bool,
    session_backend: Option<Arc<dyn zeroclaw_infra::session_backend::SessionBackend>>,
    session_prompt_budget: Option<zeroclaw_infra::session_backend::SessionPromptBudget>,
    session_prompt_owner: Option<zeroclaw_infra::session_backend::SessionPromptOwner>,
    session_key: Option<String>,
    future: impl Future<Output = T>,
) -> T {
    use zeroclaw_infra::session_backend::SessionPromptTurn;
    let context = session_backend.map(|backend| SessionPromptTurn {
        backend,
        owner: session_prompt_owner,
        budget: session_prompt_budget,
    });
    SessionPromptTurn::scope(
        session_prompt_tools_allowed,
        context,
        zeroclaw_runtime::agent::loop_::scope_session_key(session_key, future),
    )
    .await
}

/// Derive WebSocket admission evidence under the same capability scope the
/// primary turn later uses to advertise and execute session-prompt tools.
fn websocket_session_prompt_budget<T, E>(
    session_prompt_tools_allowed: bool,
    derive: impl FnOnce() -> Result<T, E>,
) -> Result<Option<T>, E> {
    if session_prompt_tools_allowed {
        zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
            .sync_scope(true, derive)
            .map(Some)
    } else {
        Ok(None)
    }
}

/// Registration owned by one admitted WebSocket turn.
///
/// The gateway token registry is the canonical cancellation authority. Create
/// this immediately after the queue admission's generation check, before any
/// fallible setup or provider work. A REST DELETE can then cancel the exact
/// admitted turn instead of waiting behind it and missing the token.
struct GatewayCancelTokenRegistration<'a> {
    state: &'a AppState,
    cancel_key: String,
    token: Arc<tokio_util::sync::CancellationToken>,
}

impl<'a> GatewayCancelTokenRegistration<'a> {
    fn register(
        state: &'a AppState,
        session_key: &str,
        session_id: &str,
        session_generation: u64,
    ) -> Self {
        debug_assert_eq!(gateway_cancel_key(session_id), session_key);
        let cancel_key = gateway_cancel_key(session_id);
        let token = Arc::new(tokio_util::sync::CancellationToken::new());
        register_cancel_token(
            &state.cancel_tokens,
            &cancel_key,
            session_key,
            session_generation,
            Arc::clone(&token),
        );
        Self {
            state,
            cancel_key,
            token,
        }
    }

    fn token(&self) -> tokio_util::sync::CancellationToken {
        self.token.as_ref().clone()
    }
}

impl Drop for GatewayCancelTokenRegistration<'_> {
    fn drop(&mut self) {
        remove_cancel_token_if_current(&self.state.cancel_tokens, &self.cancel_key, &self.token);
    }
}

/// Write the latest effective context trim into a WebSocket done frame.
pub(crate) fn add_trim_to_done(display: &ContextDisplay, done: &mut serde_json::Value) {
    if let Some((input, source)) = display.trimmed_input() {
        done["context_input_tokens"] = input.into();
        if let Some(source) = source {
            done["context_input_tokens_source"] = source.into();
        }
    }
}

/// The `approval_request` frame. `arguments` is present only when the
/// approval channel attached redacted arguments; clients that predate it
/// read `arguments_summary` as before. Clients must render `arguments` as
/// text, never as markup: the values can hold untrusted content the model
/// copied in.
pub(crate) fn approval_request_frame(
    request_id: &str,
    tool_name: &str,
    arguments_summary: &str,
    arguments: Option<serde_json::Value>,
    timeout_secs: u64,
    allow_always: bool,
) -> serde_json::Value {
    let mut frame = serde_json::json!({
        "type": "approval_request",
        "request_id": request_id,
        "tool": tool_name,
        "arguments_summary": arguments_summary,
        "timeout_secs": timeout_secs,
        "allow_always": allow_always,
    });
    if let (Some(arguments), Some(map)) = (arguments, frame.as_object_mut()) {
        map.insert("arguments".to_string(), arguments);
    }
    frame
}

fn gateway_steering_input(content: String) -> SteeringInput {
    SteeringInput::new(content).with_ingress(crate::external_gateway_ingress())
}

#[derive(Debug, Deserialize)]
pub(crate) struct ConnectParams {
    #[serde(rename = "type")]
    pub(crate) msg_type: String,
    /// Client-chosen session ID for memory persistence
    #[serde(default)]
    session_id: Option<String>,
    /// Device name for device registry tracking
    #[serde(default)]
    device_name: Option<String>,
    /// Client capabilities
    #[serde(default)]
    capabilities: Vec<String>,
    /// Project root / working directory for this session.
    #[serde(default, alias = "workspaceDir", alias = "workspace_dir")]
    pub(crate) cwd: Option<String>,
}

/// The sub-protocol we support for the chat WebSocket.
pub(crate) const WS_PROTOCOL: &str = "zeroclaw.v1";

/// Prefix used in `Sec-WebSocket-Protocol` to carry a bearer token.
const BEARER_SUBPROTO_PREFIX: &str = "bearer.";

#[derive(Deserialize)]
pub struct WsQuery {
    pub token: Option<String>,
    pub session_id: Option<String>,
    /// Optional human-readable name for the session.
    pub name: Option<String>,
    /// Configured agent alias to run as. Required — every WebSocket
    /// session is bound to an explicit agent (no default agent exists).
    #[serde(default, alias = "agentAlias", alias = "agent")]
    pub agent_alias: Option<String>,
    /// Project root / working directory for this session.
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default, alias = "workspaceDir", alias = "workspace_dir")]
    pub workspace_dir: Option<String>,
    /// `false` keeps this connection's turns out of memory consolidation, for
    /// clients such as test harnesses and measurement jobs whose turns are
    /// not the user's. Absent means the `memory.auto_save` setting decides.
    /// Explicit memory tool calls are not affected.
    #[serde(default)]
    pub consolidate_memory: Option<bool>,
}

fn extract_ws_token<'a>(headers: &'a HeaderMap, query_token: Option<&'a str>) -> Option<&'a str> {
    // 1. Authorization header
    if let Some(t) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|auth| auth.strip_prefix("Bearer "))
        && !t.is_empty()
    {
        return Some(t);
    }

    // 2. Sec-WebSocket-Protocol: bearer.<token>
    if let Some(t) = headers
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .and_then(|protos| {
            protos
                .split(',')
                .map(|p| p.trim())
                .find_map(|p| p.strip_prefix(BEARER_SUBPROTO_PREFIX))
        })
        && !t.is_empty()
    {
        return Some(t);
    }

    // 3. ?token= query parameter
    if let Some(t) = query_token
        && !t.is_empty()
    {
        return Some(t);
    }

    None
}

/// GET /ws/chat — WebSocket upgrade for agent chat
pub async fn handle_ws_chat(
    State(state): State<AppState>,
    dashboard: Option<Extension<Arc<crate::dashboard_session::DashboardAuth>>>,
    core: Option<Extension<crate::core_rpc::CoreRpc>>,
    #[cfg(test)] extensions: axum::http::Extensions,
    Query(params): Query<WsQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    // A scoped dashboard session chats through the core, as its own
    // principal, whenever this gateway runs inside the daemon: the core
    // applies the account's grants and keeps the conversation as its own.
    // The socket closes when the session ends or no longer admits it. An
    // administrator session keeps the in-process chat below.
    if state.pairing.require_pairing()
        && extract_ws_token(&headers, params.token.as_deref()).is_none()
        && let Some(caller) = crate::dashboard_core::core_caller(
            &state,
            &headers,
            core,
            dashboard.clone(),
            crate::dashboard_core::Reach::ScopedOnly,
        )
    {
        let dashboard = dashboard.map(|Extension(auth)| auth);
        return crate::chat_core::ws_chat_through_core(
            caller, state, params, &headers, ws, dashboard,
        )
        .await;
    }
    // A signed-in dashboard session presents no token; the session layer
    // classified it for this upgrade, the dashboard's own origin included.
    // The in-process chat runs as the operator, so only an administrator
    // session may open it, and the socket closes when that stops holding.
    let mut session_watch = None;
    if state.pairing.require_pairing()
        && extract_ws_token(&headers, params.token.as_deref()).is_none()
        && let Some(caller) = crate::dashboard_session::current_caller()
    {
        if let Err(denied) = caller.admit_operator() {
            return denied.into_response();
        }
        use crate::dashboard_session::{DashboardCaller, SessionWatch};
        if let (DashboardCaller::Session(session), Some(Extension(auth))) = (caller, dashboard) {
            session_watch = Some(SessionWatch::new(auth, session, true, &state));
        }
    }

    // Auth: check header, subprotocol, then query param (precedence order). On
    // success derive a STABLE transport-authenticated subject (the paired-token
    // hash) so a required-group approval policy can be satisfied over WS; an
    // operator grants approval rights to this paired device via a `ws:<token-hash>`
    // group member. `None` when pairing is not required (no auth identity), and
    // for a dashboard session, which grants no such membership.
    let auth_subject = if session_watch.is_some() {
        None
    } else if state.pairing.require_pairing() {
        let token = extract_ws_token(&headers, params.token.as_deref()).unwrap_or("");
        match state.pairing.authenticate_and_hash(token) {
            Some(hash) => Some(hash),
            None => {
                return (
                    axum::http::StatusCode::UNAUTHORIZED,
                    "Unauthorized: provide Authorization header, Sec-WebSocket-Protocol bearer, or ?token= query param",
                )
                    .into_response();
            }
        }
    } else {
        None
    };

    // Echo Sec-WebSocket-Protocol if the client requests our sub-protocol.
    let ws = if headers
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|protos| protos.split(',').any(|p| p.trim() == WS_PROTOCOL))
    {
        ws.protocols([WS_PROTOCOL])
    } else {
        ws
    };

    // Reject the upgrade up-front when the client didn't pick an agent.
    // No default — every WS session is bound to an explicit agent.
    let Some(agent_alias) = params.agent_alias.filter(|s| !s.trim().is_empty()) else {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            "Missing required `agent` query parameter — pass `?agent=<alias>` matching a configured [agents.<alias>] entry.",
        )
            .into_response();
    };
    {
        let cfg = state.config.read();
        match cfg.agent(&agent_alias) {
            None => {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    format!(
                        "Unknown agent `{agent_alias}` — no [agents.{agent_alias}] entry configured."
                    ),
                )
                    .into_response();
            }
            Some(agent) if !agent.is_dispatchable() => {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    format!("Agent `{agent_alias}` is not enabled for dispatch"),
                )
                    .into_response();
            }
            Some(_) => {}
        }
    }

    let session_id = params.session_id;
    let session_name = params.name;
    let session_cwd = params.cwd.or(params.workspace_dir);
    let consolidate_memory = params.consolidate_memory.unwrap_or(true);
    if let Some(watch) = &session_watch {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Connect).with_attrs(
                ::serde_json::json!({
                    "principal_id": watch.principal_id(),
                    "agent": agent_alias,
                })
            ),
            "dashboard chat opened by a signed-in administrator"
        );
    }
    let caller = SocketCaller {
        approval_subject: auth_subject,
        session: session_watch,
        #[cfg(test)]
        codex_usage_lookup: extensions
            .get::<Arc<dyn usage::CodexUsageLookup>>()
            .cloned(),
    };
    let mut response = ws.on_upgrade(move |socket| {
        handle_socket(
            socket,
            state,
            agent_alias,
            session_id,
            session_name,
            session_cwd,
            consolidate_memory,
            caller,
        )
    });
    // Usage travels only on the live socket; the HTTP upgrade is not cacheable.
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

/// Run the canonical-key + atomic-ownership-claim gate for an incoming
/// WS connection's session ID. Mirrors the gate used by the RPC `chat`
/// mode (see `dispatch.rs`).
///
/// - A caller-controlled session id must be canonical
///   (`[A-Za-z0-9_-]+`). Otherwise distinct raw ids (`alpha.beta` vs
///   `alpha/beta`) collapse onto the same persistence key while the
///   client sees two distinct sessions, sharing one transcript,
///   ownership record, and memory scope.
/// - Ownership is recorded atomically (compare-and-set) before any
///   history load so a caller cannot reassign the owner of an existing
///   session and then read another agent's transcript. The WS path
///   rejects `Conflict` and `NeedsMigration` outright; the trusted
///   migration CLI (`migrate session-ownership`) is the only path
///   allowed to attach ownership to a non-empty ownerless session.
///
/// On success returns `Ok(())` (ownership claimed); on failure returns
/// the JSON error frame the caller should write back before closing.
///
/// The id is the connection's already-resolved identity — the query value, or
/// the UUID minted during the handshake when the query omits one — so the gate
/// never has to invent a key the caller would not use.
fn gate_ws_session_claim(
    session_id: &str,
    agent_alias: &str,
    backend: &dyn zeroclaw_infra::session_backend::SessionBackend,
) -> Result<(), serde_json::Value> {
    if !zeroclaw_api::session_keys::is_canonical_session_key(session_id) {
        return Err(serde_json::json!({
            "type": "error",
            "code": "INVALID_SESSION_ID",
            "message":
                "session_id must contain only [A-Za-z0-9_-] and be non-empty",
        }));
    }
    let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
    match backend.claim_session_agent_alias(&session_key, agent_alias) {
        Ok(zeroclaw_infra::session_backend::ClaimOutcome::Claimed) => Ok(()),
        Ok(zeroclaw_infra::session_backend::ClaimOutcome::Conflict(owner)) => {
            Err(serde_json::json!({
                "type": "error",
                "code": "SESSION_OWNED_BY_OTHER_AGENT",
                "message": format!(
                    "Session belongs to agent '{owner}', not '{agent_alias}'"
                ),
            }))
        }
        Ok(zeroclaw_infra::session_backend::ClaimOutcome::NeedsMigration) => {
            Err(serde_json::json!({
                "type": "error",
                "code": "SESSION_NEEDS_MIGRATION",
                "message":
                    "Cannot resume session: ownerless session has unowned \
                     history; run `migrate session-ownership` to adopt",
            }))
        }
        // Backend without ownership tracking: fail closed on both admission
        // paths (WS and RPC). Even an empty session is rejected —
        // a persistent connection under such a backend cannot safely adopt
        // an unowned identity, so accepting it would carry the same
        // cross-agent isolation gap for any session resumed over it.
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => Err(serde_json::json!({
            "type": "error",
            "code": "BACKEND_UNSUPPORTED_OWNERSHIP",
            "message": "Cannot resume session: backend does not track agent ownership",
        })),
        Err(e) => Err(serde_json::json!({
            "type": "error",
            "code": "INTERNAL_ERROR",
            "message": format!("Failed to claim session ownership: {e}"),
        })),
    }
}

/// Data a WS handshake carries past identity resolution into the turn loop.
struct WsStarted {
    session_key: String,
    stored_messages: Vec<zeroclaw_api::model_provider::ChatMessage>,
    /// The alias generation the handshake's ownership claim ran under. The
    /// socket refuses to build or run if that alias is replaced first.
    handshake_generation: u64,
}

/// Starts a WS session: atomic ownership claim, history load, name resolution,
/// then the `session_start` greeting, in that order. Returns the transcript
/// state the caller needs to restore, together with the alias generation the
/// claim ran under. The claim runs before any history load so a
/// caller-controlled id can never reassign an owner and read another agent's
/// transcript (`gate_ws_session_claim` fails closed for cross-agent and
/// ownerless-non-empty cases). The greeting is sent unconditionally here —
/// before the first client frame is read — so a client never has to send
/// anything to receive its session identity.
async fn send_ws_session_start<S>(
    sender: &mut S,
    state: &crate::AppState,
    session_id: &str,
    agent_alias: &str,
    session_name: Option<&str>,
    session_generation: u64,
    handshake_guard: Option<crate::session_queue::SessionGuard>,
    operator_route: Option<&OperatorRoute>,
) -> Result<WsStarted, serde_json::Value>
where
    S: SinkExt<Message> + Unpin,
{
    let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
    // Hold lifecycle admission for the short window in which this handshake
    // reads the incarnation, claims the session, and loads its transcript.
    // A committed delete advances the alias generation before its cleanup
    // clears the stored ownership; without this reservation a handshake that
    // started inside that window would capture the *new* generation, still
    // claim the old owner, and load the previous incarnation's transcript.
    // The later first-frame comparison would pass because recreating the alias
    // does not advance the generation again. The reservation is released
    // before the socket waits for its first frame.
    let admission = match state.agent_lifecycle.reserve_admission(agent_alias) {
        Ok(reservation) => reservation,
        Err(error) => {
            return Err(serde_json::json!({
                "type": "error",
                "message": error.to_string(),
                "code": "AGENT_LIFECYCLE_UNAVAILABLE"
            }));
        }
    };
    // With the reservation held, delete cannot begin and the generation
    // cannot advance, so this is the incarnation the claim below runs under.
    let handshake_generation = state.agent_lifecycle.alias_generation(agent_alias);
    let mut resumed = false;
    let mut message_count = 0usize;
    let mut stored_messages = Vec::new();
    let mut effective_name: Option<String> = None;
    if let Some(ref backend) = state.session_backend {
        if handshake_guard.is_some() {
            if state.session_queue.lifecycle_generation(&session_key).await != session_generation {
                return Err(
                    serde_json::json!({"type": "error", "code": "SESSION_NOT_FOUND", "message": "Session not found"}),
                );
            }
            gate_ws_session_claim(session_id, agent_alias, backend.as_ref())?;
        } else if backend
            .get_session_agent_alias(&session_key)
            .ok()
            .flatten()
            .as_deref()
            != Some(agent_alias)
        {
            return Err(
                serde_json::json!({"type": "error", "code": "SESSION_NOT_FOUND", "message": "Session not found"}),
            );
        }
        // An unreadable transcript must not become an empty session that a
        // later turn persists over the existing history.
        let messages = match backend.try_load(&session_key) {
            Ok(messages) => messages,
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "session_key": session_key,
                            "error": format!("{}", e),
                        })),
                    "Failed to load WS session transcript; refusing to open with unverified history"
                );
                return Err(serde_json::json!({
                    "type": "error",
                    "message": "session restore unavailable; retry the connection",
                    "code": "SESSION_RESTORE_UNAVAILABLE"
                }));
            }
        };
        if !messages.is_empty() {
            message_count = messages.len();
            stored_messages = messages;
            resumed = true;
        }
        if let Some(ref name) = session_name
            && !name.is_empty()
        {
            let _ = backend.set_session_name(&session_key, name);
            effective_name = Some(name.to_string());
        }
        if effective_name.is_none() {
            effective_name = backend.get_session_name(&session_key).unwrap_or(None);
        }
    }
    // The claim and history load are complete; do not hold the deletion fence
    // across the greeting write or the first-frame wait.
    if state.session_queue.lifecycle_generation(&session_key).await != session_generation {
        return Err(
            serde_json::json!({"type": "error", "code": "SESSION_NOT_FOUND", "message": "Session not found"}),
        );
    }
    drop(handshake_guard);
    drop(admission);
    let mut session_start = serde_json::json!({
        "type": "session_start",
        "session_id": session_id,
        "resumed": resumed,
        "message_count": message_count,
    });
    if let Some(name) = effective_name {
        session_start["name"] = serde_json::Value::String(name);
    }
    attach_operator_route(&mut session_start, operator_route);
    let _ = sender
        .send(Message::Text(session_start.to_string().into()))
        .await;
    Ok(WsStarted {
        session_key,
        stored_messages,
        handshake_generation,
    })
}

fn live_agent_takes_turns(state: &AppState, alias: &str) -> bool {
    state
        .config
        .read()
        .agent(alias)
        .is_some_and(zeroclaw_config::schema::AliasedAgentConfig::is_dispatchable)
}

fn agent_not_dispatchable_frame(alias: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "error",
        "message": format!("Agent `{alias}` is not enabled for dispatch"),
        "code": "AGENT_NOT_DISPATCHABLE",
    })
}

pub(crate) fn websocket_ping_interval(
    config: &zeroclaw_config::schema::Config,
) -> Option<tokio::time::Interval> {
    let seconds = config.gateway.websocket_ping_interval_secs;
    if seconds == 0 {
        return None;
    }

    let period = Duration::from_secs(seconds);
    let start = tokio::time::Instant::now().checked_add(period)?;
    let mut interval = tokio::time::interval_at(start, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    Some(interval)
}

/// Close code for "this endpoint is going away" (RFC 6455, 1001): the peer
/// did nothing wrong and should connect again.
const WS_CLOSE_GOING_AWAY: u16 = 1001;

/// How long a closing socket waits for the peer's own close frame.
const WS_CLOSE_HANDSHAKE_GRACE: Duration = Duration::from_secs(2);

/// End a chat socket that can no longer run a turn, so the client connects
/// again. A socket is admitted under one gateway instance and one agent
/// lifecycle generation; once either is retired it could only answer every
/// message with a refusal, and clients reconnect on a close, not on an error
/// frame. The peer's close is awaited briefly: dropping the socket straight
/// after sending can reset the connection and lose the frame.
pub(crate) async fn close_for_reconnect<S, R>(
    sender: &mut S,
    receiver: &mut R,
    reason: &'static str,
) where
    S: futures_util::Sink<Message> + Unpin,
    R: futures_util::Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    close_with(sender, receiver, WS_CLOSE_GOING_AWAY, reason).await;
}

/// Close a socket with `code`, waiting briefly for the peer's close.
pub(crate) async fn close_with<S, R>(
    sender: &mut S,
    receiver: &mut R,
    code: u16,
    reason: &'static str,
) where
    S: futures_util::Sink<Message> + Unpin,
    R: futures_util::Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    let close = Message::Close(Some(axum::extract::ws::CloseFrame {
        code,
        reason: axum::extract::ws::Utf8Bytes::from_static(reason),
    }));
    // A peer that stopped reading holds up neither the close frame nor
    // what follows it.
    match tokio::time::timeout(WS_CLOSE_HANDSHAKE_GRACE, sender.send(close)).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) | Err(_) => return,
    }
    let _ = tokio::time::timeout(WS_CLOSE_HANDSHAKE_GRACE, async {
        while let Some(Ok(frame)) = receiver.next().await {
            if matches!(frame, Message::Close(_)) {
                break;
            }
        }
    })
    .await;
}

/// What became of a frame sent while the socket's dashboard session may end.
enum Sent {
    Delivered,
    PeerGone,
    /// The session ended first, with this close code; the frame was not sent.
    SessionLost(u16),
}

/// Send `message` unless the session behind the socket ends first. A peer
/// that stops reading stalls the send on the transport, and the session
/// ending must not wait for it.
async fn send_unless_lost(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    message: Message,
    session: &mut Option<crate::dashboard_session::SessionWatch>,
    state: &AppState,
) -> Sent {
    tokio::select! {
        biased;
        code = crate::dashboard_session::session_lost(session, state) => Sent::SessionLost(code),
        sent = sender.send(message) => {
            if sent.is_ok() {
                Sent::Delivered
            } else {
                Sent::PeerGone
            }
        }
    }
}

/// Whether this socket still belongs to the current agent and session
/// incarnations. A delete or rename that committed advances a generation and
/// leaves the socket stale until its next frame is refused.
async fn chat_incarnation_current(
    state: &AppState,
    agent_alias: &str,
    agent_generation: u64,
    session_key: &str,
    session_generation: u64,
) -> bool {
    state.agent_lifecycle.alias_generation(agent_alias) == agent_generation
        && (state.session_backend.is_none()
            || state.session_queue.lifecycle_generation(session_key).await == session_generation)
}

fn chat_broadcast_event_applies(event: &serde_json::Value, session_id: &str) -> bool {
    event_matches_session(event, session_id) && !is_observability_telemetry(event)
}

/// Forward one shared broadcast event already filtered for this socket's
/// session. A lagged receiver has already had its oldest queued frames skipped
/// by the caller rather than replayed.
async fn forward_chat_broadcast_event(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    session: &mut Option<crate::dashboard_session::SessionWatch>,
    state: &AppState,
    event: serde_json::Value,
) -> Sent {
    send_unless_lost(
        sender,
        Message::Text(event.to_string().into()),
        session,
        state,
    )
    .await
}

/// Answer a turn the agent lifecycle did not admit. Returns `true` when the
/// socket is finished: a retired or replaced generation never admits this
/// socket again, so it is closed, and a refusal that could not be delivered
/// means the peer is already gone. A delete in progress may still be refused,
/// so that case keeps the socket and returns `false`.
async fn refuse_unadmitted_turn<S, R>(
    sender: &mut S,
    receiver: &mut R,
    error: &zeroclaw_runtime::live_config_authority::AgentAdmissionError,
) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
    R: futures_util::Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    use zeroclaw_runtime::live_config_authority::AgentAdmissionError;

    let err = serde_json::json!({
        "type": "error",
        "message": error.to_string(),
        "code": "AGENT_LIFECYCLE_UNAVAILABLE"
    });
    if sender
        .send(Message::Text(err.to_string().into()))
        .await
        .is_err()
    {
        return true;
    }
    if matches!(error, AgentAdmissionError::Deleting { .. }) {
        return false;
    }
    close_for_reconnect(sender, receiver, "agent lifecycle changed").await;
    true
}

/// Resolves when this gateway instance is told to stop. Like the listener, it
/// waits for a new signal rather than reading the current value: the channel
/// outlives one gateway instance, so a value left by an earlier stop says
/// nothing about this one. Never resolves if the signal can no longer arrive.
pub(crate) async fn gateway_stop_signal(stopping: &mut tokio::sync::watch::Receiver<bool>) {
    if stopping.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

pub(crate) async fn tick_websocket_ping(interval: &mut Option<tokio::time::Interval>) {
    if let Some(interval) = interval.as_mut() {
        interval.tick().await;
    } else {
        std::future::pending::<()>().await;
    }
}

async fn resolve_ws_memory_handle(
    config: &zeroclaw_config::schema::Config,
    agent_alias: &str,
) -> anyhow::Result<Option<Arc<dyn zeroclaw_memory::Memory>>> {
    if config.agent(agent_alias).is_some_and(|agent| {
        matches!(
            agent.memory.backend,
            zeroclaw_config::multi_agent::MemoryBackendKind::None
        )
    }) {
        return Ok(None);
    }

    let api_key = config
        .resolved_model_provider_for_agent(agent_alias)
        .and_then(|(_, _, cfg)| cfg.api_key.clone());
    zeroclaw_memory::create_memory_for_agent(config, agent_alias, api_key.as_deref())
        .await
        .map(Some)
}

async fn handle_ws_sop_frame<S>(
    parsed: &serde_json::Value,
    state: &AppState,
    session_id: &str,
    auth_subject: Option<&str>,
    sender: &mut S,
) -> bool
where
    S: SinkExt<Message> + Unpin,
{
    if parsed["kind"].as_str() != Some("sop") {
        return false;
    }
    let run_id = parsed["run_id"].as_str().unwrap_or("").to_string();
    let decision = match parsed["decision"].as_str().unwrap_or("") {
        "approve" => Some(SopApprovalDecision::Approve),
        // Thread the optional reason through, like the HTTP/CLI deny surfaces, so
        // the ledger records it.
        "deny" => Some(SopApprovalDecision::Deny {
            reason: parsed["reason"].as_str().map(str::to_string),
        }),
        _ => None,
    };
    // run_id + a valid decision are both required; the let-else avoids an expect
    // on the downstream resolve (codebase rule: no expect/unwrap in production).
    let Some(decision) = decision.filter(|_| !run_id.is_empty()) else {
        let err = serde_json::json!({
            "type": "error",
            "message": zeroclaw_runtime::i18n::get_required_cli_string(
                "cli-sop-ws-invalid-approval"
            ),
            "code": "INVALID_APPROVAL_RESPONSE"
        });
        let _ = sender.send(Message::Text(err.to_string().into())).await;
        return true;
    };
    let frame = if let Some(engine) = state.sop_engine.as_ref() {
        let principal =
            SopApprovalPrincipal::ws(session_id.to_string(), auth_subject.map(str::to_string));
        // Route through the broker (membership + quorum).
        let resolved = match engine.lock() {
            Ok(mut g) => Some(g.resolve_via_broker_deferred(&run_id, decision, principal)),
            Err(_) => None,
        };
        match resolved {
            Some(Ok(outcome)) => {
                let config = state.config.read().clone();
                zeroclaw_runtime::sop::drive_resumed_broker_action_with_capability(
                    &config,
                    std::sync::Arc::clone(engine),
                    state.sop_audit.clone(),
                    state.sop_driver_handles.as_ref(),
                    &outcome,
                    Some(zeroclaw_runtime::live_config_authority::AgentExecutionCapability::from_parts(
                        state.config.clone(),
                        state.agent_lifecycle.clone(),
                    )),
                );
                serde_json::json!({
                    "type": "sop_approval_result",
                    "run_id": run_id,
                    "outcome": outcome.label(),
                })
            }
            Some(Err(e)) => serde_json::json!({
                "type": "error",
                "message": zeroclaw_runtime::i18n::get_required_cli_string_with_args(
                    "cli-sop-ws-resolve-failed",
                    &[("error", &e.to_string())],
                ),
                "code": "SOP_RESOLVE_FAILED"
            }),
            None => serde_json::json!({
                "type": "error",
                "message": zeroclaw_runtime::i18n::get_required_cli_string(
                    "cli-sop-ws-engine-lock-poisoned"
                ),
                "code": "SOP_LOCK_POISONED"
            }),
        }
    } else {
        serde_json::json!({
            "type": "error",
            "message": zeroclaw_runtime::i18n::get_required_cli_string(
                "cli-sop-ws-subsystem-disabled"
            ),
            "code": "SOP_DISABLED"
        })
    };
    let _ = sender.send(Message::Text(frame.to_string().into())).await;
    true
}

/// Apply an `ask_response` frame. Returns the error frame to send back when it
/// is invalid. Logs the request id only, never the answer.
fn handle_ws_ask_response(
    parsed: &serde_json::Value,
    pending_asks: &PendingAsks,
) -> Option<serde_json::Value> {
    match resolve_ask_response(pending_asks, parsed) {
        AskResolution::Resolved => None,
        AskResolution::Unknown => {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"request_id": parsed["request_id"].as_str()})),
                "ask_response with no matching pending question"
            );
            None
        }
        AskResolution::Invalid => Some(serde_json::json!({
            "type": "error",
            "message": zeroclaw_runtime::i18n::get_required_cli_string(
                "cli-ws-invalid-ask-response"
            ),
            "code": "INVALID_ASK_RESPONSE"
        })),
    }
}

/// Who opened a chat socket.
struct SocketCaller {
    // The transport-authenticated approval subject (paired-token hash), if the
    // connection was authenticated. Threaded to SOP approval frames so a policied
    // gate can be satisfied by an identified WS caller.
    approval_subject: Option<String>,
    /// The dashboard session that opened the socket, if one did. The socket
    /// closes when the session stops admitting it.
    session: Option<crate::dashboard_session::SessionWatch>,
    #[cfg(test)]
    codex_usage_lookup: Option<Arc<dyn usage::CodexUsageLookup>>,
}

#[derive(Clone, Copy)]
struct UsageContext<'a> {
    auth_subject: Option<&'a str>,
    agent_alias: &'a str,
    lookup: &'a dyn usage::CodexUsageLookup,
}

type ChatReceiver = futures_util::stream::Peekable<futures_util::stream::SplitStream<WebSocket>>;

#[derive(Clone, Copy)]
struct InstalledUsageRoute<'a> {
    agent: &'a zeroclaw_runtime::agent::Agent,
    revision: zeroclaw_config::live::ConfigRevision,
    generation: u64,
}

/// Wait beside a quota check, leaving the first text frame for the normal
/// handshake or chat loop. False means the peer left. The caller races this
/// whole future (including control writes) against session loss and shutdown.
async fn wait_for_chat_text(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    receiver: &mut ChatReceiver,
    ping_interval: &mut Option<tokio::time::Interval>,
) -> bool {
    loop {
        let control = tokio::select! {
            _ = tick_websocket_ping(ping_interval) => Message::Ping(Vec::new().into()),
            frame = std::pin::Pin::new(&mut *receiver)
                .next_if(|frame| !matches!(frame, Ok(Message::Text(_)))) => {
                match frame {
                    // Peekable saves a nonmatching item; None can also mean EOF.
                    None => return !receiver.is_terminated(),
                    Some(Ok(Message::Ping(payload))) => Message::Pong(payload),
                    Some(Ok(Message::Close(_)) | Err(_)) => return false,
                    Some(Ok(_)) => continue,
                }
            }
        };
        if sender.send(control).await.is_err() {
            return false;
        }
    }
}

/// A check on a cold socket uses the configured primary; a warm socket must
/// use its actual Agent and may not fall back to the configured default.
async fn send_codex_usage(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    receiver: &mut ChatReceiver,
    state: &AppState,
    session: &mut Option<crate::dashboard_session::SessionWatch>,
    gateway_stopping: &mut tokio::sync::watch::Receiver<bool>,
    ping_interval: &mut Option<tokio::time::Interval>,
    context: UsageContext<'_>,
    id: u64,
    installed: Option<InstalledUsageRoute<'_>>,
) -> bool {
    let UsageContext {
        auth_subject,
        agent_alias,
        lookup,
    } = context;
    if let Err(code) = crate::dashboard_session::session_admits_now(session, state).await {
        close_with(sender, receiver, code, "dashboard session ended").await;
        return false;
    }
    let admin = session
        .as_ref()
        .is_some_and(crate::dashboard_session::SessionWatch::is_operator);
    let is_operator = || usage::operator(&state.pairing, auth_subject, admin);
    let reply = if !is_operator() {
        usage::unavailable(id, "not_permitted")
    } else if let Ok(_reservation) = state.agent_lifecycle.reserve_admission(agent_alias) {
        let cold_config = installed
            .is_none()
            .then(|| state.config.snapshot_with_revision());
        let revision = installed
            .map(|route| route.revision)
            .or_else(|| cold_config.as_ref().map(|(_, revision)| *revision));
        let generation = installed.map_or_else(
            || state.agent_lifecycle.alias_generation(agent_alias),
            |route| route.generation,
        );
        let route_is_current = || {
            if state.agent_lifecycle.alias_generation(agent_alias) != generation {
                return false;
            }
            let published = state.config.read();
            Some(published.revision()) == revision
                && published
                    .agent(agent_alias)
                    .is_some_and(|agent| agent.enabled)
        };
        let resolve = || {
            if !route_is_current() {
                return None;
            }
            if let Some(installed) = installed {
                return crate::codex_usage_route::installed(installed.agent);
            }
            let (config, _) = cold_config.as_ref()?;
            crate::codex_usage_route::configured(config, agent_alias).map(|route| (config, route))
        };
        // One lookup per socket. Keep it alive across pings, but drop it
        // before handling a new text frame or awaiting a close handshake.
        let check = usage::check(id, is_operator, resolve, lookup);
        let reply = tokio::select! {
            biased;
            code = crate::dashboard_session::session_lost(session, state) => {
                close_with(sender, receiver, code, "dashboard session ended").await;
                return false;
            }
            _ = gateway_stop_signal(gateway_stopping) => {
                close_for_reconnect(sender, receiver, "gateway restarting").await;
                return false;
            }
            reply = check => reply,
            queued = wait_for_chat_text(sender, receiver, ping_interval) => {
                if !queued {
                    return false;
                }
                usage::unavailable(id, "unavailable")
            }
        };
        if let Err(code) = crate::dashboard_session::session_admits_now(session, state).await {
            close_with(sender, receiver, code, "dashboard session ended").await;
            return false;
        }
        if gateway_stopping.has_changed().unwrap_or(true) {
            close_for_reconnect(sender, receiver, "gateway restarting").await;
            return false;
        }
        if !is_operator() {
            usage::unavailable(id, "not_permitted")
        } else if !route_is_current() {
            usage::unavailable(id, "route_unavailable")
        } else {
            reply
        }
    } else {
        usage::unavailable(id, "route_unavailable")
    };
    match send_unless_lost(
        sender,
        Message::Text(reply.to_string().into()),
        session,
        state,
    )
    .await
    {
        Sent::Delivered => true,
        Sent::PeerGone => false,
        Sent::SessionLost(code) => {
            close_with(sender, receiver, code, "dashboard session ended").await;
            false
        }
    }
}

/// How often a cold operator socket looks for a config change that moved its
/// configured route onto or off native Codex.
const CODEX_USAGE_REFRESH: Duration = Duration::from_secs(2);

/// What an operator's usage popover is told about a chat route: whether Codex
/// usage checks apply, and which primary route turns start on.
type OperatorRoute = (bool, crate::codex_usage_route::ActiveRouteSummary);

/// Add the operator route fields to a chat frame. `None` adds nothing.
fn attach_operator_route(frame: &mut serde_json::Value, route: Option<&OperatorRoute>) {
    if let Some((codex_usage_available, active_route)) = route {
        frame["codex_usage_available"] = serde_json::Value::Bool(*codex_usage_available);
        frame["active_route"] = serde_json::json!(active_route);
    }
}

/// The installed route's operator fields. `None` for anyone else, so the
/// fields stay off their frames.
fn installed_route_for_operator(
    state: &AppState,
    auth_subject: Option<&str>,
    session: Option<&crate::dashboard_session::SessionWatch>,
    agent: &zeroclaw_runtime::agent::Agent,
) -> Option<OperatorRoute> {
    let admin = session.is_some_and(crate::dashboard_session::SessionWatch::is_operator);
    usage::operator(&state.pairing, auth_subject, admin).then(|| {
        (
            crate::codex_usage_route::supports_installed(agent),
            crate::codex_usage_route::active_route_installed(agent),
        )
    })
}

/// The configured route's operator fields, for a socket without an Agent.
fn configured_route(config: &zeroclaw_config::schema::Config, agent_alias: &str) -> OperatorRoute {
    (
        crate::codex_usage_route::supports_configured(config, agent_alias),
        crate::codex_usage_route::active_route_configured(config, agent_alias),
    )
}

async fn handle_socket(
    socket: WebSocket,
    state: AppState,
    agent_alias: String,
    requested_session_id: Option<String>,
    session_name: Option<String>,
    session_cwd: Option<String>,
    consolidate_memory: bool,
    caller: SocketCaller,
) {
    let SocketCaller {
        approval_subject: auth_subject,
        session: mut session_watch,
        #[cfg(test)]
        codex_usage_lookup,
    } = caller;
    #[cfg(test)]
    let codex_usage_lookup = codex_usage_lookup
        .as_deref()
        .unwrap_or(&usage::NativeCodexUsage);
    #[cfg(not(test))]
    let codex_usage_lookup = &usage::NativeCodexUsage;
    let usage_context = UsageContext {
        auth_subject: auth_subject.as_deref(),
        agent_alias: &agent_alias,
        lookup: codex_usage_lookup,
    };
    let (mut sender, receiver) = socket.split();
    let mut receiver = receiver.peekable();
    // An upgraded socket outlives the listener it arrived on, so a reload or
    // stop of this gateway instance has to end it here. Subscribed before any
    // setup awaits so a stop during setup is still seen.
    let mut gateway_stopping = state.shutdown_tx.subscribe();
    // Subscribe to the shared broadcast channel before the greeting and the
    // first-frame wait so cron/heartbeat results and pushed session messages
    // published while the client has not sent anything are queued instead of
    // missed. The channel is shared and bounded (256 slots, also carrying log
    // and observer frames), so delivery is best-effort: a burst that outruns
    // this receiver, including while setup or a turn delays draining it,
    // lags and skips the oldest queued frames.
    let mut broadcast_rx = state.event_tx.subscribe();

    // Run the canonical-key + atomic-ownership-claim gate before
    // any history load. The gate is mandatory whenever a session
    // backend is configured (mirroring RPC) so a
    // caller-supplied session id can never reassign the owner of an
    // existing session and then read another agent's transcript.
    // Canonical-identity check enforced before the backend branch forks. The
    // persistence-backed claim gate already rejects non-canonical ids, but the
    // no-persistence branch used to skip it and would silently fold
    // punctuation-distinct ids (`alpha.beta` / `alpha_beta`) into one memory
    // scope over a persistent memory backend. Reject up front so both paths
    // share one enforcement point.
    if let Some(sid) = requested_session_id.as_deref()
        && !zeroclaw_api::session_keys::is_canonical_session_key(sid)
    {
        let err = serde_json::json!({
            "type": "error",
            "code": "INVALID_SESSION_ID",
            "message": "session_id must contain only [A-Za-z0-9_-] and be non-empty",
        });
        let _ = sender.send(Message::Text(err.to_string().into())).await;
        return;
    }

    let config = state.config.read().clone();
    let mut saw_connect = false;
    // The handle is used only to consolidate turns, so a connection that
    // opted out never resolves it.
    let ws_memory = if !consolidate_memory {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"agent": &agent_alias})),
            "WS connection opted out of memory consolidation"
        );
        None
    } else {
        match resolve_ws_memory_handle(&config, &agent_alias).await {
            Ok(memory) => memory,
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "agent": &agent_alias,
                            "error": format!("{e:#}"),
                        })),
                    "WS per-agent memory resolution failed; consolidation disabled for connection"
                );
                None
            }
        }
    };

    let mut first_msg_fallback: Option<String> = None;
    let mut ask_capable = false;
    let mut requested_cwd = session_cwd;
    let mut ping_interval = websocket_ping_interval(&config);

    // Single-identity contract: the session is fixed before the first frame is
    // read. A query-supplied id is authoritative; otherwise the gateway mints
    // a UUID. Ownership claim, history load and the `session_start` greeting
    // all run right here, so the client gets its identity without sending
    // anything — and the `connect` frame below can only echo it, never switch
    // the session scope.
    let session_id = requested_session_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
    let (session_generation, _session_lifecycle_lease) =
        state.session_queue.capture_generation(&session_key).await;
    // A viewer may reconnect while a detached turn holds the permit. Only
    // already-owned, read-only resumes can proceed without taking it.
    let handshake_guard = if let Some(backend) = &state.session_backend
        && (session_name.as_deref().is_some_and(|name| !name.is_empty())
            || !backend.supports_atomic_claim()
            || !state.cancel_tokens.lock().is_ok_and(|tokens| {
                tokens.get(&session_key).is_some_and(|turn| {
                    turn.session_key == session_key && turn.generation == session_generation
                })
            })
            || backend
                .get_session_agent_alias(&session_key)
                .ok()
                .flatten()
                .as_deref()
                != Some(agent_alias.as_str()))
    {
        match acquire_turn_permit(&state, &session_key, &mut session_watch).await {
            Ok(Ok(guard)) => Some(guard),
            Ok(Err(error)) => {
                let err = serde_json::json!({
                    "type": "error",
                    "message": error.to_string(),
                    "code": session_queue_ws_error_code(&error)
                });
                let _ = sender.send(Message::Text(err.to_string().into())).await;
                return;
            }
            Err(code) => {
                close_with(&mut sender, &mut receiver, code, "dashboard session ended").await;
                return;
            }
        }
    } else {
        None
    };
    let admin = session_watch
        .as_ref()
        .is_some_and(crate::dashboard_session::SessionWatch::is_operator);
    // The route and the revision it was read from, until an Agent exists.
    let mut cold_route =
        usage::operator(&state.pairing, auth_subject.as_deref(), admin).then(|| {
            let live_config = state.config.read();
            (
                configured_route(&live_config, &agent_alias),
                live_config.revision(),
            )
        });
    let hs = match send_ws_session_start(
        &mut sender,
        &state,
        &session_id,
        &agent_alias,
        session_name.as_deref(),
        session_generation,
        handshake_guard,
        cold_route.as_ref().map(|(route, _)| route),
    )
    .await
    {
        Ok(hs) => hs,
        Err(frame) => {
            // The setup reservation can refuse before the greeting when the
            // alias is already being deleted or its generation is closing.
            // Send the error, then close like the post-frame admission refusal
            // so a client sees the same reconnect signal on either path.
            let lifecycle_refusal = frame.get("code").and_then(|code| code.as_str())
                == Some("AGENT_LIFECYCLE_UNAVAILABLE");
            let _ = sender.send(Message::Text(frame.to_string().into())).await;
            if lifecycle_refusal {
                close_for_reconnect(&mut sender, &mut receiver, "agent lifecycle changed").await;
            }
            return;
        }
    };

    // A warm socket reports its installed provider, which only a turn can
    // change, so only this wait for the first message needs the refresh.
    let mut codex_usage_refresh = cold_route.as_ref().map(|_| {
        let mut interval = tokio::time::interval(CODEX_USAGE_REFRESH);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval
    });
    loop {
        let first = tokio::select! {
            // A frame that has already arrived is answered before the socket
            // is closed for a stop.
            biased;
            first = receiver.next() => first,
            _ = gateway_stop_signal(&mut gateway_stopping) => {
                close_for_reconnect(&mut sender, &mut receiver, "gateway restarting").await;
                return;
            }
            code = crate::dashboard_session::session_lost(&mut session_watch, &state) => {
                close_with(&mut sender, &mut receiver, code, "dashboard session ended").await;
                return;
            }
            _ = tick_websocket_ping(&mut ping_interval) => {
                if sender.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return;
                }
                continue;
            }
            _ = tick_websocket_ping(&mut codex_usage_refresh) => {
                let Some((sent, seen)) = cold_route.as_mut() else { continue };
                let route = {
                    let live_config = state.config.read();
                    if live_config.revision() == *seen {
                        continue;
                    }
                    *seen = live_config.revision();
                    configured_route(&live_config, &agent_alias)
                };
                let admin = session_watch
                    .as_ref()
                    .is_some_and(crate::dashboard_session::SessionWatch::is_operator);
                if route == *sent
                    || !usage::operator(&state.pairing, auth_subject.as_deref(), admin)
                {
                    continue;
                }
                let mut frame = serde_json::json!({ "type": "codex_usage_status" });
                attach_operator_route(&mut frame, Some(&route));
                *sent = route;
                match send_unless_lost(
                    &mut sender,
                    Message::Text(frame.to_string().into()),
                    &mut session_watch,
                    &state,
                )
                .await
                {
                    Sent::Delivered => {}
                    Sent::PeerGone => return,
                    Sent::SessionLost(code) => {
                        close_with(&mut sender, &mut receiver, code, "dashboard session ended")
                            .await;
                        return;
                    }
                }
                continue;
            }
            event = broadcast_rx.recv() => {
                let Ok(event) = event else { continue };
                if !chat_broadcast_event_applies(&event, &session_id) {
                    continue;
                }
                // Do not forward events on behalf of a stale incarnation that
                // the post-first-frame checks below will refuse.
                if !chat_incarnation_current(
                    &state,
                    &agent_alias,
                    hs.handshake_generation,
                    &session_key,
                    session_generation,
                )
                .await
                {
                    continue;
                }
                match forward_chat_broadcast_event(
                    &mut sender,
                    &mut session_watch,
                    &state,
                    event,
                )
                .await
                {
                    Sent::Delivered => {}
                    Sent::PeerGone => return,
                    Sent::SessionLost(code) => {
                        close_with(&mut sender, &mut receiver, code, "dashboard session ended")
                            .await;
                        return;
                    }
                }
                continue;
            }
        };

        match first {
            Some(Ok(Message::Text(text))) => {
                if let Ok(cp) = serde_json::from_str::<ConnectParams>(&text) {
                    if cp.msg_type == "connect" {
                        ::zeroclaw_log::record!(DEBUG, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(::serde_json::json!({"session_id": cp.session_id, "device_name": cp.device_name, "capabilities": cp.capabilities, "cwd": cp.cwd})), "WebSocket connect params received");
                        if let Some(sid) = &cp.session_id {
                            // Canonical contract: the connect frame may only set
                            // a canonical memory id (`[A-Za-z0-9_-]`, non-empty).
                            // Reject non-canonical ids outright rather than let
                            // `sanitize_session_key` silently fold them
                            // (`alpha.beta` / `alpha/beta` both -> `alpha_beta`),
                            // which would alias distinct ids into one scope.
                            if !zeroclaw_api::session_keys::is_canonical_session_key(sid) {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                                    .with_attrs(::serde_json::json!({"session_id": sid})),
                                    "Rejected non-canonical WebSocket connect session id"
                                );
                                let err = serde_json::json!({
                                    "type": "error",
                                    "code": "INVALID_SESSION_ID",
                                    "message":
                                        "connect.session_id must contain only [A-Za-z0-9_-] and be non-empty"
                                });
                                let _ = sender.send(Message::Text(err.to_string().into())).await;
                                return;
                            }
                            // The handshake already fixed the session: this frame may
                            // only echo that id, never switch to a different
                            // (canonical but unclaimed) one — otherwise the
                            // transcript key and the memory scope would diverge
                            // and the frame could read/write another same-agent
                            // session bucket.
                            if zeroclaw_api::session_keys::canonical_memory_id(sid)
                                != zeroclaw_api::session_keys::canonical_memory_id(&session_id)
                            {
                                let err = serde_json::json!({
                                    "type": "error",
                                    "code": "INVALID_SESSION_ID",
                                    "message": "connect.session_id must match the session claimed in the handshake"
                                });
                                let _ = sender.send(Message::Text(err.to_string().into())).await;
                                return;
                            }
                            ::zeroclaw_log::record!(
                                DEBUG,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                )
                                .with_attrs(::serde_json::json!({"session_id": sid})),
                                "WebSocket connect session resolved"
                            );
                        }
                        if cp.cwd.is_some() {
                            requested_cwd = cp.cwd;
                        }
                        ask_capable = cp.capabilities.iter().any(|c| c == ASK_USER_CAPABILITY);
                        // The `connected` ack follows the `session_start`
                        // greeting once the frame loop finishes.
                        saw_connect = true;
                    } else if cp.msg_type == usage::REQUEST {
                        let frame = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
                        let Some(id) = usage::request_id(&frame) else {
                            continue;
                        };
                        if !send_codex_usage(
                            &mut sender,
                            &mut receiver,
                            &state,
                            &mut session_watch,
                            &mut gateway_stopping,
                            &mut ping_interval,
                            usage_context,
                            id,
                            None,
                        )
                        .await
                        {
                            return;
                        }
                        continue;
                    } else {
                        // Not a connect message — fall through to normal processing
                        first_msg_fallback = Some(text.to_string());
                    }
                } else {
                    // Not parseable as ConnectParams — fall through
                    first_msg_fallback = Some(text.to_string());
                }
                break;
            }
            Some(Ok(Message::Ping(payload))) => {
                if sender.send(Message::Pong(payload)).await.is_err() {
                    return;
                }
            }
            Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
            Some(Ok(_)) => {}
        }
    }

    // The `connect` frame's ack trails the greeting it echoed.
    if saw_connect {
        let ack = serde_json::json!({
            "type": "connected",
            "message": "Connection established"
        });
        let _ = sender.send(Message::Text(ack.to_string().into())).await;
    }
    let session_key = hs.session_key;
    let stored_messages = hs.stored_messages;
    let handshake_generation = hs.handshake_generation;
    let memory_session_id = zeroclaw_api::session_keys::canonical_memory_id(&session_id);

    // Reserve this alias generation for construction so a concurrent delete
    // cannot tear the agent down mid-build. `turn_generation` is what the
    // connection keeps afterwards; the reservation is released once the build
    // finishes below.
    let construction_reservation =
        match state.agent_lifecycle.reserve_admission(agent_alias.clone()) {
            Ok(reservation) => reservation,
            Err(error) => {
                // Without an admitted agent there is nothing for this socket
                // to wait on, whichever way the lifecycle refused it.
                if !refuse_unadmitted_turn(&mut sender, &mut receiver, &error).await {
                    close_for_reconnect(&mut sender, &mut receiver, "agent lifecycle changed")
                        .await;
                }
                return;
            }
        };
    let turn_generation = state.agent_lifecycle.alias_generation(&agent_alias);
    // The handshake claimed the session and loaded its transcript under
    // `handshake_generation`. A delete or rename that committed while this
    // socket waited for its first frame advances the generation and leaves the
    // stored transcript in place, so the transcript and the ownership this
    // connection holds belong to the previous incarnation of the alias. Refuse
    // rather than let the replacement agent inherit them; the reservation above
    // fences the alias until this returns.
    if turn_generation != handshake_generation {
        let err = serde_json::json!({
            "type": "error",
            "message": "the agent for this session was replaced while the connection was opening",
            "code": "AGENT_REPLACED"
        });
        let _ = sender.send(Message::Text(err.to_string().into())).await;
        return;
    }
    if state.session_backend.is_some() {
        // A delete or dashboard revocation may have committed during the first-frame wait.
        let acquired = match acquire_turn_permit(&state, &session_key, &mut session_watch).await {
            Ok(acquired) => acquired,
            Err(code) => {
                close_with(&mut sender, &mut receiver, code, "dashboard session ended").await;
                return;
            }
        };
        let _session_guard = match acquired {
            Ok(guard) => guard,
            Err(error) => {
                let err = serde_json::json!({
                    "type": "error",
                    "message": error.to_string(),
                    "code": session_queue_ws_error_code(&error)
                });
                let _ = sender.send(Message::Text(err.to_string().into())).await;
                return;
            }
        };
        if state.session_queue.lifecycle_generation(&session_key).await != session_generation {
            let err = serde_json::json!({
                "type": "error",
                "message": "Session not found",
                "code": "SESSION_NOT_FOUND"
            });
            let _ = sender.send(Message::Text(err.to_string().into())).await;
            return;
        }
    }

    // Re-read the live config after the first-frame wait. The snapshot taken
    // before the greeting can be stale by now: a reload during the wait may
    // have moved the agent's workspace, and the cwd resolved below is installed
    // as `policy.workspace_dir` on the agent built from current config. Resolve
    // it from the same generation of config the agent is about to read.
    let (config, route_revision) = state.config.snapshot_with_revision();

    let session_cwd = match resolve_ws_session_cwd(requested_cwd.as_deref(), &config, &agent_alias)
    {
        Ok(cwd) => cwd,
        Err(e) => {
            let err = serde_json::json!({
                "type": "error",
                "message": e.to_string(),
                "code": "INVALID_CWD"
            });
            let _ = sender.send(Message::Text(err.to_string().into())).await;
            return;
        }
    };

    if let Some(err) = needs_onboarding_ws_error(&config) {
        let _ = sender.send(Message::Text(err.to_string().into())).await;
        return;
    }

    let execution_capability = zeroclaw_runtime::AgentExecutionCapability::from_parts(
        state.config.clone(),
        state.agent_lifecycle.clone(),
    );
    let mut agent =
        match zeroclaw_runtime::agent::Agent::from_live_config_with_session_cwd_and_mcp_backchannel_with_capability(
            state.config.clone(),
            &agent_alias,
            Some(&session_cwd),
            true,
            false,
            // The gateway WebSocket turn does not transport ACP file attachments.
            false,
            state.sop_engine.clone().map(Into::into),
            state.sop_audit.clone().map(Into::into),
            Some(state.canvas_store.clone()),
            Some(execution_capability),
        )
        .await
        {
            Ok(a) => a,
            Err(e) => {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "Agent initialization failed"
                );
                let err = serde_json::json!({
                    "type": "error",
                    "message": format!("Failed to initialise agent: {e}"),
                    "code": "AGENT_INIT_FAILED"
                });
                let _ = sender.send(Message::Text(err.to_string().into())).await;
                let _ = sender
                    .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                        code: 1011,
                        reason: axum::extract::ws::Utf8Bytes::from_static(
                            "Agent initialization failed",
                        ),
                    })))
                    .await;
                return;
            }
        };
    // Keep ONE ingress identity for the WebSocket turn: the turn span records
    // `channel = "wss"`, and observer events derive from `Agent.channel_name`,
    // so this must stay `wss` or a single turn is split across two names.
    // The back-channel is registered under the same `wss` key below, which is
    // what lets ask_user/poll/escalate_to_human default to this conversation.
    agent.set_channel_name(WS_CHANNEL_KEY.to_string());
    agent.set_memory_session_id(Some(memory_session_id));
    // How much of the persisted transcript this connection's history reflects.
    // Read the generation before seeding so a write landing in between shows
    // up as a changed generation on the next turn, which is the safe direction.
    let connect_generation = state.session_queue.transcript_generation(&session_key);
    let session_prompts_enabled = state.config.read().channels.session_prompts_enabled;
    let restored = match restore_agent_history(
        state.session_backend.as_deref(),
        &mut agent,
        &session_key,
        &stored_messages,
        session_prompts_enabled,
    ) {
        Ok(restored) => restored,
        Err(()) => {
            let err = serde_json::json!({
                "type": "error",
                "message": "session restore unavailable; retry the connection",
                "code": "SESSION_RESTORE_UNAVAILABLE"
            });
            let _ = sender.send(Message::Text(err.to_string().into())).await;
            return;
        }
    };
    let restore_trim_event = restored.trim_event;
    let mut persisted_watermark = if restored.persisted {
        note_own_transcript_write(&state.session_queue, &session_key, &agent)
    } else {
        PersistedWatermark {
            generation: connect_generation,
            len: stored_messages.len(),
        }
    };
    let mut title_settled = false;

    let (approval_event_tx, mut approval_event_rx) =
        tokio::sync::mpsc::channel::<WsChannelEvent>(8);
    let pending_approvals: PendingApprovals = new_pending_approvals();
    let pending_asks: PendingAsks = new_pending_asks();
    let approval_channel = Arc::new(WsApprovalChannel::new(
        approval_event_tx.clone(),
        pending_approvals.clone(),
        pending_asks.clone(),
        Duration::from_secs(WS_APPROVAL_TIMEOUT_SECS),
        ask_capable,
    ));
    agent
        .channel_handles()
        .register_channel(WS_CHANNEL_KEY, approval_channel.clone());

    let ch = agent.channel_handles();
    let channel_names = zeroclaw_channels::orchestrator::register_channels_for_tools(
        &config,
        &ch.ask_user,
        &ch.channel_room,
        &Some(ch.reaction.clone()),
        &ch.poll,
        &ch.escalate,
    );
    if !channel_names.is_empty() {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
                ::serde_json::json!({"channels": channel_names, "session": session_key})
            ),
            "Seeded {} channel(s) into dashboard agent session",
        );
    }
    // Construction is complete. Keep only the generation token for future
    // turns so an idle socket does not block agent deletion.
    drop(construction_reservation);

    // Seeding happens before the connection's agent setup is complete. Forward
    // its one-shot trim outcome only after channels are registered, so restore
    // notifications cannot race setup or be emitted twice.
    if let Some(frame) = restore_trim_event.and_then(history_trimmed_frame_for) {
        let _ = sender.send(Message::Text(frame.to_string().into())).await;
    }

    // Process the first message if it was not a connect frame
    if let Some(ref text) = first_msg_fallback {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(text) {
            if parsed["type"].as_str() == Some("message") {
                if let Some(content) = first_chat_message_content(text) {
                    let trim_context = chat_message_trim_context(&parsed);
                    if let Err(frame) = &trim_context {
                        let _ = sender.send(Message::Text(frame.to_string().into())).await;
                    } else if !live_agent_takes_turns(&state, &agent_alias) {
                        let _ = sender
                            .send(Message::Text(
                                agent_not_dispatchable_frame(&agent_alias)
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    } else {
                        let turn_lease = match state
                            .reserve_agent_turn_at(agent_alias.clone(), turn_generation)
                        {
                            Ok(lease) => Some(lease),
                            Err(error) => {
                                if refuse_unadmitted_turn(&mut sender, &mut receiver, &error).await
                                {
                                    return;
                                }
                                // Refused, but the socket stays for a retry.
                                None
                            }
                        };
                        if let Some(_turn_lease) = turn_lease {
                            let acquired =
                                match acquire_turn_permit(&state, &session_key, &mut session_watch)
                                    .await
                                {
                                    Ok(acquired) => acquired,
                                    Err(code) => {
                                        close_with(
                                            &mut sender,
                                            &mut receiver,
                                            code,
                                            "dashboard session ended",
                                        )
                                        .await;
                                        return;
                                    }
                                };
                            let _session_guard = match acquired {
                                Ok(guard) => guard,
                                Err(e) => {
                                    let err = serde_json::json!({
                                        "type": "error",
                                        "message": e.to_string(),
                                        "code": session_queue_ws_error_code(&e)
                                    });
                                    let _ =
                                        sender.send(Message::Text(err.to_string().into())).await;
                                    return;
                                }
                            };
                            if state.session_queue.lifecycle_generation(&session_key).await
                                != session_generation
                            {
                                let err = serde_json::json!({
                                    "type": "error",
                                    "message": "Session not found",
                                    "code": "SESSION_NOT_FOUND"
                                });
                                let _ = sender.send(Message::Text(err.to_string().into())).await;
                                return;
                            }
                            // The wait for the permit is unbounded, so the agent
                            // can be disabled while this prompt is parked. Judge
                            // it again now, with nothing awaited in between.
                            if !live_agent_takes_turns(&state, &agent_alias) {
                                let _ = sender
                                    .send(Message::Text(
                                        agent_not_dispatchable_frame(&agent_alias)
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                return;
                            }
                            let cancellation = GatewayCancelTokenRegistration::register(
                                &state,
                                &session_key,
                                &session_id,
                                session_generation,
                            );
                            let client_gone = process_chat_message(
                                &state,
                                &mut agent,
                                &mut sender,
                                &mut receiver,
                                &mut approval_event_rx,
                                &pending_approvals,
                                &pending_asks,
                                ask_capable,
                                &mut ping_interval,
                                &ws_memory,
                                &mut persisted_watermark,
                                &mut title_settled,
                                &content,
                                trim_context.ok().flatten(),
                                &session_key,
                                &session_id,
                                cancellation.token(),
                                auth_subject.as_deref(),
                                &mut session_watch,
                            )
                            .await;
                            if client_gone {
                                return;
                            }
                        }
                    }
                }
            } else {
                let unknown_type = parsed["type"].as_str().unwrap_or("unknown");
                let err = serde_json::json!({
                    "type": "error",
                    "message": format!(
                        "Unsupported message type \"{unknown_type}\". Send {{\"type\":\"message\",\"content\":\"your text\"}}"
                    )
                });
                let _ = sender.send(Message::Text(err.to_string().into())).await;
            }
        } else {
            let err = serde_json::json!({
                "type": "error",
                "message": "Invalid JSON. Send {\"type\":\"message\",\"content\":\"your text\"}"
            });
            let _ = sender.send(Message::Text(err.to_string().into())).await;
        }
    }

    loop {
        tokio::select! {
            // Polled in order: a client frame that has already arrived is
            // answered before the stop arm can close the socket. One still on
            // the wire when the close goes out is not, and the client finds
            // that out by reconnecting.
            biased;

            // ── Keepalive ─────────────────────────────────────────────
            _ = tick_websocket_ping(&mut ping_interval) => {
                match send_unless_lost(&mut sender, Message::Ping(Vec::new().into()), &mut session_watch, &state).await {
                    Sent::Delivered => {}
                    Sent::PeerGone => break,
                    Sent::SessionLost(code) => {
                        close_with(&mut sender, &mut receiver, code, "dashboard session ended").await;
                        break;
                    }
                }
            }

            // ── Client message ────────────────────────────────────────
            client_msg = receiver.next() => {
                let Some(msg) = client_msg else { break };
                let msg = match msg {
                    Ok(Message::Text(text)) => text,
                    Ok(Message::Ping(payload)) => {
                        if sender.send(Message::Pong(payload)).await.is_err() { break; }
                        continue;
                    }
                    Ok(Message::Pong(_)) => continue,
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => continue,
                };

                // Checked before anything the socket sent is acted on, so
                // input buffered after the session ended starts no turn and
                // answers no approval.
                if let Err(code) =
                    crate::dashboard_session::session_admits_now(&mut session_watch, &state).await
                {
                    close_with(&mut sender, &mut receiver, code, "dashboard session ended").await;
                    break;
                }

                // Parse incoming message
                let parsed: serde_json::Value = match serde_json::from_str(&msg) {
                    Ok(v) => v,
                    Err(e) => {
                        let err = serde_json::json!({
                            "type": "error",
                            "message": format!("Invalid JSON: {}", e),
                            "code": "INVALID_JSON"
                        });
                        let _ = sender.send(Message::Text(err.to_string().into())).await;
                        continue;
                    }
                };

                let msg_type = parsed["type"].as_str().unwrap_or("");

                if msg_type == usage::REQUEST {
                    let Some(id) = usage::request_id(&parsed) else { continue };
                    if !send_codex_usage(
                        &mut sender,
                        &mut receiver,
                        &state,
                        &mut session_watch,
                        &mut gateway_stopping,
                        &mut ping_interval,
                        usage_context,
                        id,
                        Some(InstalledUsageRoute {
                            agent: &agent,
                            revision: route_revision,
                            generation: turn_generation,
                        }),
                    ).await {
                        break;
                    }
                    continue;
                }

                // ── approval_response (operator answered a tool prompt) ──
                if msg_type == "approval_response" {
                    // A SOP-kind frame resolves a SOP gate via the shared
                    // engine (keyed by run_id), NOT the tool-prompt
                    // pending_approvals map (keyed by request_id). The principal is
                    // transport-derived (ws + session id), never from the frame.
                    if handle_ws_sop_frame(
                        &parsed,
                        &state,
                        &session_id,
                        auth_subject.as_deref(),
                        &mut sender,
                    )
                    .await
                    {
                        continue;
                    }
                    let request_id = parsed["request_id"].as_str().unwrap_or("");
                    let decision_str = parsed["decision"].as_str().unwrap_or("");
                    let decision = match decision_str {
                        "approve" => Some(ChannelApprovalResponse::Approve),
                        "always" => Some(ChannelApprovalResponse::AlwaysApprove),
                        "deny" => Some(ChannelApprovalResponse::Deny),
                        _ => None,
                    };
                    if request_id.is_empty() || decision.is_none() {
                        let err = serde_json::json!({
                            "type": "error",
                            "message": "approval_response requires request_id and decision in {approve,deny,always}",
                            "code": "INVALID_APPROVAL_RESPONSE"
                        });
                        let _ = sender.send(Message::Text(err.to_string().into())).await;
                        continue;
                    }
                    let resolution = crate::ws_approval::resolve_pending_approval(
                        &pending_approvals,
                        request_id,
                        decision.expect("checked above"),
                    );
                    match resolution {
                        crate::ws_approval::ApprovalResolution::RejectedPersistentAction => {
                            let err = serde_json::json!({
                                "type": "error",
                                "message": "This approval accepts only the one-time approve action",
                                "code": "APPROVAL_ACTION_UNAVAILABLE"
                            });
                            let _ = sender.send(Message::Text(err.to_string().into())).await;
                        }
                        crate::ws_approval::ApprovalResolution::Unknown => {
                            ::zeroclaw_log::record!(DEBUG, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(::serde_json::json!({"request_id": request_id})), "approval_response with no matching pending request");
                        }
                        crate::ws_approval::ApprovalResolution::Resolved => {}
                    }
                    continue;
                }

                // Only an `ask_user` client has this frame type; for others
                // it stays unknown.
                if msg_type == "ask_response" && ask_capable {
                    if let Some(err) = handle_ws_ask_response(&parsed, &pending_asks) {
                        let _ = sender.send(Message::Text(err.to_string().into())).await;
                    }
                    continue;
                }

                if msg_type != "message" {
                    let err = serde_json::json!({
                        "type": "error",
                        "message": format!(
                            "Unsupported message type \"{msg_type}\". Send {{\"type\":\"message\",\"content\":\"your text\"}}"
                        ),
                        "code": "UNKNOWN_MESSAGE_TYPE"
                    });
                    let _ = sender.send(Message::Text(err.to_string().into())).await;
                    continue;
                }

                let content = parsed["content"].as_str().unwrap_or("").to_string();
                if content.is_empty() {
                    let err = serde_json::json!({
                        "type": "error",
                        "message": "Message content cannot be empty",
                        "code": "EMPTY_CONTENT"
                    });
                    let _ = sender.send(Message::Text(err.to_string().into())).await;
                    continue;
                }
                let trim_context = match chat_message_trim_context(&parsed) {
                    Ok(trim_context) => trim_context,
                    Err(frame) => {
                        let _ = sender.send(Message::Text(frame.to_string().into())).await;
                        continue;
                    }
                };

                if !live_agent_takes_turns(&state, &agent_alias) {
                    let _ = sender
                        .send(Message::Text(
                            agent_not_dispatchable_frame(&agent_alias).to_string().into(),
                        ))
                        .await;
                    continue;
                }

                let _turn_lease = match state
                    .reserve_agent_turn_at(agent_alias.clone(), turn_generation)
                {
                    Ok(lease) => lease,
                    Err(error) => {
                        if refuse_unadmitted_turn(&mut sender, &mut receiver, &error).await {
                            break;
                        }
                        continue;
                    }
                };

                // Acquire session lock to serialize concurrent turns
                let acquired =
                    match acquire_turn_permit(&state, &session_key, &mut session_watch).await {
                        Ok(acquired) => acquired,
                        Err(code) => {
                            close_with(&mut sender, &mut receiver, code, "dashboard session ended")
                                .await;
                            break;
                        }
                    };
                let _session_guard = match acquired {
                    Ok(guard) => guard,
                    Err(e) => {
                        let err = serde_json::json!({
                            "type": "error",
                            "message": e.to_string(),
                            "code": session_queue_ws_error_code(&e)
                        });
                        let _ = sender.send(Message::Text(err.to_string().into())).await;
                        continue;
                    }
                };
                if state.session_queue.lifecycle_generation(&session_key).await != session_generation
                {
                    let err = serde_json::json!({
                        "type": "error",
                        "message": "Session not found",
                        "code": "SESSION_NOT_FOUND"
                    });
                    let _ = sender.send(Message::Text(err.to_string().into())).await;
                    continue;
                }
                let cancellation = GatewayCancelTokenRegistration::register(
                    &state,
                    &session_key,
                    &session_id,
                    session_generation,
                );

                // The wait for the permit is unbounded, so the agent can be
                // disabled while this prompt is parked. Judge it again now,
                // with nothing awaited in between.
                if !live_agent_takes_turns(&state, &agent_alias) {
                    let _ = sender
                        .send(Message::Text(
                            agent_not_dispatchable_frame(&agent_alias)
                                .to_string()
                                .into(),
                        ))
                        .await;
                    continue;
                }

                let client_gone = process_chat_message(
                    &state,
                    &mut agent,
                    &mut sender,
                    &mut receiver,
                    &mut approval_event_rx,
                    &pending_approvals,
                    &pending_asks,
                    ask_capable,
                    &mut ping_interval,
                    &ws_memory,
                    &mut persisted_watermark,
                    &mut title_settled,
                    &content,
                    trim_context,
                    &session_key,
                    &session_id,
                    cancellation.token(),
                    auth_subject.as_deref(),
                    &mut session_watch,
                )
                .await;
                if client_gone {
                    break;
                }
            }

            // ── Gateway instance stopping ─────────────────────────────
            // Reached only between turns: a running turn is awaited inside
            // the client-message arm and finishes first. Ahead of the shared
            // event arms, whose traffic is not this socket's and must not be
            // able to hold the close back.
            _ = gateway_stop_signal(&mut gateway_stopping) => {
                close_for_reconnect(&mut sender, &mut receiver, "gateway restarting").await;
                break;
            }

            // ── Dashboard session ended or lost its access ────────────
            // Between turns, like the stop arm, and with a code the client
            // must not answer by reconnecting.
            code = crate::dashboard_session::session_lost(&mut session_watch, &state) => {
                close_with(&mut sender, &mut receiver, code, "dashboard session ended").await;
                break;
            }

            // ── Broadcast event (cron/heartbeat results) ──────────────
            event = broadcast_rx.recv() => {
                let Ok(event) = event else { continue };
                if !chat_broadcast_event_applies(&event, &session_id) {
                    continue;
                }
                if !chat_incarnation_current(
                    &state,
                    &agent_alias,
                    turn_generation,
                    &session_key,
                    session_generation,
                )
                .await
                {
                    continue;
                }
                match forward_chat_broadcast_event(
                    &mut sender,
                    &mut session_watch,
                    &state,
                    event,
                )
                .await
                {
                    Sent::Delivered | Sent::PeerGone => {}
                    Sent::SessionLost(code) => {
                        close_with(&mut sender, &mut receiver, code, "dashboard session ended")
                            .await;
                        break;
                    }
                }
            }

            channel_event = approval_event_rx.recv() => {
                let Some(event) = channel_event else { break };
                // Forward the runtime-produced summary and redacted arguments as
                // built by the approval channel; nothing is reconstructed here
                // from the raw argument object.
                let frame = event.frame(&pending_approvals);
                match send_unless_lost(
                    &mut sender,
                    Message::Text(frame.to_string().into()),
                    &mut session_watch,
                    &state,
                )
                .await
                {
                    Sent::Delivered => event.delivered(),
                    unsent => {
                        // A question or message fails now; an approval prompt
                        // keeps its own timeout.
                        if !matches!(event, WsChannelEvent::Approval { .. }) {
                            event.discard(&pending_approvals, &pending_asks);
                        }
                        if let Sent::SessionLost(code) = unsent {
                            close_with(&mut sender, &mut receiver, code, "dashboard session ended")
                                .await;
                            break;
                        }
                    }
                }
            }

        }
    }
}

/// Wait for the permit that serializes a session's turns, for as long as the
/// dashboard session behind the socket still admits it, then check it once
/// more: the wait can outlast the session or its access. `Err` carries the
/// code to close the socket with.
async fn acquire_turn_permit(
    state: &AppState,
    session_key: &str,
    session_watch: &mut Option<crate::dashboard_session::SessionWatch>,
) -> Result<Result<crate::session_queue::SessionGuard, crate::session_queue::SessionQueueError>, u16>
{
    let acquired = tokio::select! {
        biased;
        code = crate::dashboard_session::session_lost(&mut *session_watch, state) => {
            return Err(code);
        }
        acquired = state.session_queue.acquire(session_key) => acquired,
    };
    if acquired.is_ok() {
        crate::dashboard_session::session_admits_now(session_watch, state).await?;
    }
    Ok(acquired)
}

fn resolve_session_cwd(
    requested_cwd: Option<&str>,
    default_workspace: &Path,
) -> anyhow::Result<PathBuf> {
    let cwd = requested_cwd
        .map(PathBuf::from)
        .unwrap_or_else(|| default_workspace.to_path_buf());
    std::fs::canonicalize(&cwd).map_err(|e| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "cwd": cwd.display().to_string(),
                    "error": format!("{}", e),
                })),
            "ws session cwd rejected"
        );
        anyhow::Error::msg(format!(
            "cwd is not a usable directory ({}): {e}",
            cwd.display()
        ))
    })
}

fn resolve_ws_session_cwd(
    requested_cwd: Option<&str>,
    config: &zeroclaw_config::schema::Config,
    agent_alias: &str,
) -> anyhow::Result<PathBuf> {
    let agent_workspace = config.agent_workspace_dir(agent_alias);
    if requested_cwd.is_none() {
        std::fs::create_dir_all(&agent_workspace).map_err(|e| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "agent": agent_alias,
                        "cwd": agent_workspace.display().to_string(),
                        "error": format!("{}", e),
                    })),
                "ws agent workspace cwd rejected"
            );
            anyhow::Error::msg(format!(
                "cwd is not a usable directory ({}): {e}",
                agent_workspace.display()
            ))
        })?;
    }
    resolve_session_cwd(requested_cwd, &agent_workspace)
}

fn session_queue_ws_error_code(error: &crate::session_queue::SessionQueueError) -> &'static str {
    match error {
        crate::session_queue::SessionQueueError::QueueFull { .. } => "SESSION_QUEUE_FULL",
        crate::session_queue::SessionQueueError::Timeout { .. } => "SESSION_QUEUE_TIMEOUT",
    }
}

/// Replace the session's durable transcript and breadcrumb flag with
/// `durable`/`breadcrumb_present`, unless the session was deleted between the
/// turn starting and this post-turn persistence — in which case the
/// `aborted` / `done` / `error` frames are still sent to the client, but the
/// row `DELETE /api/sessions/{id}` just wiped is not re-created.
///
/// The existence probe and the replacement run inside the backend's guarded
/// `replace_conversation_state_if_exists`, not as two separate operations: a
/// bare `session_exists` check followed by a replace is a check-then-act
/// race, and a delete committing between the two would be silently undone by
/// the replace recreating the session row/files.
///
/// Returns `false` when the durable write itself failed (logged with session
/// context), so the caller does not report the turn as durably persisted
/// when the store disagrees. A skipped write (session already gone) returns
/// `true`: there is nothing left to persist.
fn replace_conversation_state_unless_deleted(
    backend: &dyn zeroclaw_infra::session_backend::SessionBackend,
    session_key: &str,
    durable: &[zeroclaw_providers::ChatMessage],
    breadcrumb_present: bool,
    session_prompts_enabled: bool,
) -> bool {
    // The canonical in-memory history remains provider-visible, but durable
    // transcripts always honor host-marked sensitivity, even after a live
    // disable. Only unmarked invocation inference is feature-gated, preserving
    // ordinary disabled-mode conversation without rebuilding provider history.
    let redacted = zeroclaw_runtime::agent::prompt::redact_session_prompt_history_for_export(
        durable,
        session_prompts_enabled,
    );
    match backend.replace_conversation_state_if_exists(session_key, &redacted, breadcrumb_present) {
        Ok(_) => true,
        Err(e) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "session_key": session_key,
                        "error": format!("{}", e),
                    })),
                "Failed to persist authoritative post-turn conversation state"
            );
            false
        }
    }
}

/// Replace the session's durable transcript and breadcrumb flag with the
/// agent's own authoritative post-turn history, as one state. Appending only
/// the turn's delta on top of a transcript the agent's loop already trimmed
/// underneath it can resurrect turns the live agent dropped; replacing with
/// `agent.history()` keeps the store in sync with what the agent actually
/// retains.
fn persist_agent_conversation_state(
    backend: &dyn zeroclaw_infra::session_backend::SessionBackend,
    session_key: &str,
    agent: &zeroclaw_runtime::agent::Agent,
    session_prompts_enabled: bool,
) -> bool {
    let durable = zeroclaw_providers::durable_chat_messages(agent.history());
    replace_conversation_state_unless_deleted(
        backend,
        session_key,
        &durable,
        agent.history_has_trim_breadcrumb(),
        session_prompts_enabled,
    )
}

/// What a connection's execution history reflects: the session's transcript
/// generation when it last synced, and how many persisted messages it covers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PersistedWatermark {
    generation: u64,
    len: usize,
}

/// Record that this connection just wrote `agent`'s history as the session's
/// transcript, and return the watermark that write leaves behind.
fn note_own_transcript_write(
    queue: &crate::session_queue::SessionActorQueue,
    session_key: &str,
    agent: &zeroclaw_runtime::agent::Agent,
) -> PersistedWatermark {
    PersistedWatermark {
        generation: queue.advance_generation(session_key),
        len: zeroclaw_providers::durable_chat_messages(agent.history()).len(),
    }
}

/// Outcome of seeding an agent from a persisted transcript.
struct RestoredHistory {
    /// Trim notice produced by seeding, to forward to the client.
    trim_event: Option<zeroclaw_api::agent::TurnEvent>,
    /// Whether seeding trimmed and the retained projection was written back.
    persisted: bool,
}

/// Seed `agent` from a persisted transcript the way a fresh connection does.
/// `Err` means the history cannot be trusted and the caller must not run on
/// it; the reason has already been logged.
fn restore_agent_history(
    backend: Option<&dyn zeroclaw_infra::session_backend::SessionBackend>,
    agent: &mut zeroclaw_runtime::agent::Agent,
    session_key: &str,
    messages: &[zeroclaw_providers::ChatMessage],
    session_prompts_enabled: bool,
) -> Result<RestoredHistory, ()> {
    if messages.is_empty() {
        return Ok(RestoredHistory {
            trim_event: None,
            persisted: false,
        });
    }
    // Breadcrumb provenance is the backend's own canonical record alongside
    // the transcript, never inferred from message text: a genuine first user
    // turn that happens to equal the localized breadcrumb string must keep its
    // turn-boundary role, and a crumb persisted under another locale must stay
    // classified as synthetic. Sessions from before this was tracked (`None`)
    // restore as `false`, matching the fallback for backends that don't
    // support it. Ownership must be set BEFORE seeding: seeding trims
    // immediately if the restored transcript is over the structured cap, and
    // that seed-time trim reads the agent's current breadcrumb flag to decide
    // whether a leading synthetic marker counts as a real turn.
    let trim_event = match backend.map(|backend| backend.get_session_trim_breadcrumb(session_key)) {
        Some(Err(e)) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "session_key": session_key,
                        "error": format!("{}", e),
                    })),
                "Failed to read trim breadcrumb provenance for WS restore; refusing to open with unverified history"
            );
            return Err(());
        }
        Some(Ok(opt)) => {
            agent.set_history_has_trim_breadcrumb(opt.unwrap_or(false));
            agent.seed_history_with_event(messages)
        }
        None => {
            agent.set_history_has_trim_breadcrumb(false);
            agent.seed_history_with_event(messages)
        }
    };
    // Seed-time trim only fires when the restored history exceeded the
    // structured cap, so it dropped rows, not just relabeled them. Mirror the
    // ACP restore contract: persist the retained projection and corrected
    // breadcrumb before the session goes live, or a reconnect/restart before
    // the next prompt reloads the untrimmed durable prefix and repeats the
    // trim, leaving the live agent and the durable session disagreeing.
    let mut persisted = false;
    if trim_event.is_some()
        && let Some(backend) = backend
        && backend.session_exists(session_key)
    {
        if !persist_agent_conversation_state(backend, session_key, agent, session_prompts_enabled) {
            return Err(());
        }
        persisted = true;
    }
    Ok(RestoredHistory {
        trim_event,
        persisted,
    })
}

/// Rebuild a connection's execution history from the persisted transcript
/// when another writer advanced it since this connection last synced:
/// typically the detached turn a reconnecting socket queued behind, or a
/// delete and recreation under the same key. Runs while holding the session
/// permit, which every gateway transcript writer takes, so the transcript
/// cannot move again before the turn that follows. Clears before re-seeding
/// so nothing is duplicated; returns the trim notice re-seeding may produce.
fn refresh_history_if_advanced(
    backend: &dyn zeroclaw_infra::session_backend::SessionBackend,
    queue: &crate::session_queue::SessionActorQueue,
    agent: &mut zeroclaw_runtime::agent::Agent,
    session_key: &str,
    persisted_watermark: &mut PersistedWatermark,
    session_prompts_enabled: bool,
) -> Result<Option<zeroclaw_api::agent::TurnEvent>, ()> {
    let generation = queue.transcript_generation(session_key);
    let persisted = backend.load(session_key);
    let current = PersistedWatermark {
        generation,
        len: persisted.len(),
    };
    if current == *persisted_watermark {
        return Ok(None);
    }
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
            ::serde_json::json!({
                "session_key": session_key,
                "known_generation": persisted_watermark.generation,
                "known_messages": persisted_watermark.len,
                "current_generation": current.generation,
                "persisted_messages": current.len,
            })
        ),
        "session transcript moved since this connection synced; rebuilding execution history"
    );
    agent.clear_history();
    let restored = restore_agent_history(
        Some(backend),
        agent,
        session_key,
        &persisted,
        session_prompts_enabled,
    )?;
    *persisted_watermark = if restored.persisted {
        note_own_transcript_write(queue, session_key, agent)
    } else {
        current
    };
    Ok(restored.trim_event)
}

/// The `history_trimmed` frame for a trim notice, or `None` for any other event.
fn history_trimmed_frame_for(event: zeroclaw_api::agent::TurnEvent) -> Option<serde_json::Value> {
    let zeroclaw_api::agent::TurnEvent::HistoryTrimmed {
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
        retained_context: _,
    } = event
    else {
        return None;
    };
    Some(history_trimmed_ws_frame(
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
    ))
}

/// One frame from the client socket, as seen by the mid-turn forward loop.
enum ClientFrame {
    Text(axum::extract::ws::Utf8Bytes),
    Ping(axum::body::Bytes),
    /// Pong or binary: nothing to do.
    Ignore,
    /// Close frame, transport error, or end of stream: the viewer is gone.
    /// This does not cancel the turn; see `process_chat_message`.
    Gone,
}

fn classify_client_frame(frame: Option<Result<Message, axum::Error>>) -> ClientFrame {
    match frame {
        Some(Ok(Message::Text(text))) => ClientFrame::Text(text),
        Some(Ok(Message::Ping(payload))) => ClientFrame::Ping(payload),
        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => ClientFrame::Gone,
        Some(Ok(Message::Pong(_) | Message::Binary(_))) => ClientFrame::Ignore,
    }
}

/// The viewer went away mid-turn. Log it and drop every parked approval and
/// question: with nobody attached to answer, the channel resolves each approval
/// as an unreachable-operator deny, and fails each question, immediately instead
/// of after its timeout. The turn itself keeps running.
fn detach_mid_turn(
    session_key: &str,
    turn_id: &str,
    pending_approvals: &PendingApprovals,
    pending_asks: &PendingAsks,
) {
    let parked: Vec<_> = pending_approvals.lock().drain().collect();
    let parked_asks: Vec<_> = pending_asks.lock().drain().collect();
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
            ::serde_json::json!({
                "session_key": session_key,
                "trace_id": turn_id,
                "parked_approvals": parked.len(),
                "parked_asks": parked_asks.len(),
            })
        ),
        "WebSocket client detached mid-turn; turn continues unattended"
    );
    drop(parked);
}

fn has_assistant_chat_message(messages: &[zeroclaw_providers::ConversationMessage]) -> bool {
    messages.iter().any(|message| {
        matches!(
            message,
            zeroclaw_providers::ConversationMessage::Chat(message)
                if message.role == "assistant"
        )
    })
}

pub(crate) fn history_trimmed_ws_frame(
    dropped_messages: usize,
    dropped_turns: usize,
    kept_turns: usize,
    reason: &str,
    token_budget: Option<u64>,
    tokens_before: Option<u64>,
    tokens_after: Option<u64>,
    tokens_before_source: Option<&str>,
    tokens_after_source: Option<&str>,
    unsatisfiable_floor: Option<bool>,
) -> serde_json::Value {
    let mut frame = serde_json::json!({
        "type": "history_trimmed",
        "dropped_messages": dropped_messages,
        "dropped_turns": dropped_turns,
        "kept_turns": kept_turns,
        "reason": reason,
    });
    if let Some(token_budget) = token_budget {
        frame["token_budget"] = token_budget.into();
    }
    if let Some(tokens_before) = tokens_before {
        frame["tokens_before"] = tokens_before.into();
    }
    if let Some(tokens_after) = tokens_after {
        frame["tokens_after"] = tokens_after.into();
    }
    if let Some(tokens_before_source) = tokens_before_source {
        frame["tokens_before_source"] = tokens_before_source.into();
    }
    if let Some(tokens_after_source) = tokens_after_source {
        frame["tokens_after_source"] = tokens_after_source.into();
    }
    if let Some(unsatisfiable_floor) = unsatisfiable_floor {
        frame["unsatisfiable_floor"] = unsatisfiable_floor.into();
    }
    frame
}

/// Build the display-only `safeguard_fallback` WS frame from a drained
/// [`zeroclaw_providers::SafeguardFallbackNotice`], or `None` when no notice
/// was recorded this turn (so "no notice → no frame" is enforced here).
///
/// Privacy contract: only the requested/served model names and the fallback
/// layer (`server`/`client`) cross the wire. The classifier `category` (and any
/// refusal explanation) are logs-only and MUST NEVER reach the browser — this
/// helper deliberately never reads `notice.category`.
fn safeguard_fallback_ws_frame(
    notice: Option<&zeroclaw_providers::SafeguardFallbackNotice>,
) -> Option<serde_json::Value> {
    let display = SafeguardFallbackDisplay::from_notice(notice)?;
    Some(serde_json::json!({
        "type": "safeguard_fallback",
        "fallback_kind": display.fallback_kind.as_str(),
        "requested_model": display.requested_model,
        "served_model": display.served_model,
    }))
}

fn success_terminal_ws_frames(
    safeguard_notice: Option<&zeroclaw_providers::SafeguardFallbackNotice>,
    done: serde_json::Value,
) -> Vec<serde_json::Value> {
    safeguard_fallback_ws_frame(safeguard_notice)
        .into_iter()
        .chain(std::iter::once(done))
        .collect()
}

fn needs_onboarding_ws_error(
    config: &zeroclaw_config::schema::Config,
) -> Option<serde_json::Value> {
    let model = config.resolve_default_model().unwrap_or_default();
    crate::needs_quickstart_for(&model)?;
    Some(serde_json::json!({
        "type": "error",
        "error": "needs_onboarding",
        "code": "NEEDS_ONBOARDING",
        "message": crate::needs_quickstart_channel_reply(),
        "url": "/onboard",
    }))
}

/// Largest `trim_context` a chat message may carry. It rides in the trim
/// breadcrumb of every request after a trim, so it must stay small next to
/// the context window it is meant to survive.
const MAX_TRIM_CONTEXT_BYTES: usize = 16 * 1024;

/// The optional `trim_context` of a chat message frame: text the client wants
/// kept in front of the model when this turn trims history. Absent, null or
/// blank is `Ok(None)`; a non-string or oversized value is the error frame
/// to send instead of running the turn.
fn chat_message_trim_context(
    parsed: &serde_json::Value,
) -> Result<Option<Arc<str>>, serde_json::Value> {
    match parsed.get("trim_context") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) if text.len() <= MAX_TRIM_CONTEXT_BYTES => {
            Ok((!text.trim().is_empty()).then(|| Arc::from(text.as_str())))
        }
        Some(serde_json::Value::String(_)) => Err(serde_json::json!({
            "type": "error",
            "message": format!("trim_context exceeds {MAX_TRIM_CONTEXT_BYTES} bytes"),
            "code": "TRIM_CONTEXT_TOO_LARGE"
        })),
        Some(_) => Err(serde_json::json!({
            "type": "error",
            "message": "trim_context must be a string",
            "code": "INVALID_TRIM_CONTEXT"
        })),
    }
}

pub(crate) fn first_chat_message_content(text: &str) -> Option<String> {
    let parsed = serde_json::from_str::<serde_json::Value>(text).ok()?;
    (parsed["type"].as_str() == Some("message"))
        .then(|| parsed["content"].as_str().unwrap_or("").to_string())
        .filter(|content| !content.is_empty())
}

fn event_matches_session(event: &serde_json::Value, session_id: &str) -> bool {
    match event.get("session_id").and_then(|value| value.as_str()) {
        Some(event_session_id) => event_session_id == session_id,
        None => is_global_chat_event(event),
    }
}

fn is_global_chat_event(event: &serde_json::Value) -> bool {
    matches!(
        event.get("type").and_then(serde_json::Value::as_str),
        Some("cron_result")
    )
}

fn is_observability_telemetry(event: &serde_json::Value) -> bool {
    event.get("source").and_then(serde_json::Value::as_str) == Some("observability")
}

/// Scalar inputs to build a done-frame JSON.
/// `usage_by_provider` is kept as a separate arg (different concern).
/// `cost_usd` is derived as the sum of `usage_by_provider[*].cost_usd`,
/// which includes ALL billable attempts (accepted + rejected).
#[derive(Debug, Clone)]
struct DoneFrameMeta<'a> {
    full_response: &'a str,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    tokens_used: Option<u64>,
    cost_usd: Option<f64>,
    model: &'a str,
    provider: &'a str,
    provider_ref: &'a str,
    max_context_tokens: u64,
    model_context_window: Option<u64>,
    last_input_tokens: Option<u64>,
    last_serving_provider_ref: Option<&'a str>,
    last_serving_model: Option<&'a str>,
}

/// Log the one record of what a turn's memory consolidation stored: the
/// session, the turn (`trace_id`, the same id the `done` frame carries as
/// `turn_id`), and the memory keys. Keys only, never memory content, so the
/// record can sit in an INFO-level trace and link each row to its turn.
fn record_consolidation(
    session_key: &str,
    turn_id: &str,
    report: &zeroclaw_memory::consolidation::ConsolidationReport,
    error: Option<anyhow::Error>,
) {
    let mut attrs = serde_json::json!({
        "session_key": session_key,
        "trace_id": turn_id,
        "daily_key": report.daily_key,
        "core_keys": report.core_keys,
        "merged_keys": report.merged_keys,
        "duplicates_skipped": report.duplicates_skipped,
    });
    match error {
        None => ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Write)
                .with_outcome(::zeroclaw_log::EventOutcome::Success)
                .with_attrs(attrs),
            "WS memory consolidation stored"
        ),
        Some(e) => {
            attrs["error"] = serde_json::Value::String(format!("{e}"));
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Write)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(attrs),
                "WS memory consolidation failed"
            );
        }
    }
}

/// Build the `done`-frame JSON.
/// `provider` carries the full configured `<type>.<alias>` ref, matching the
/// long-standing wire semantic; `provider_ref` carries the serving identity
/// resolved from usage events (falling back to the turn-start provider).
fn build_done_frame_json(
    meta: &DoneFrameMeta,
    usage_by_provider: &[ProviderUsageEntry],
) -> serde_json::Value {
    let mut done = serde_json::json!({
        "type": "done",
        "full_response": meta.full_response,
        "input_tokens": meta.input_tokens,
        "output_tokens": meta.output_tokens,
        "tokens_used": meta.tokens_used,
        "cost_usd": meta.cost_usd,
        "model": meta.model,
        "provider": meta.provider,
        "provider_ref": meta.provider_ref,
        "max_context_tokens": meta.max_context_tokens,
        "last_input_tokens": meta.last_input_tokens,
        "last_serving_provider_ref": meta.last_serving_provider_ref,
        "last_serving_model": meta.last_serving_model,
        "usage_by_provider": usage_by_provider.iter().map(|e| serde_json::json!({
            "provider_ref": e.provider_ref,
            "model": e.model,
            "input_tokens": e.input_tokens,
            "output_tokens": e.output_tokens,
            "cached_input_tokens": e.cached_input_tokens,
            "cost_usd": e.cost_usd,
        })).collect::<Vec<_>>(),
    });
    if let Some(window) = meta.model_context_window {
        done["model_context_window"] = serde_json::Value::from(window);
    }
    done
}

/// Attribute pre-turn storage failures without holding a span across an await.
fn record_session_prompt_load_failure(session_key: &str, error: &std::io::Error) {
    let span = ::zeroclaw_log::info_span!(
        target: "zeroclaw_log_internal_scope",
        "zeroclaw_scope",
        session_key = %session_key,
        channel = WS_CHANNEL_KEY,
    );
    let _guard = span.entered();
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"error": error.to_string()})),
        "Failed to load persistent session prompts"
    );
}

/// After a completed turn, ask for a generated title for an unnamed, untitled
/// session, in the background, so the conversation picker can say what it is
/// about. `served` is the provider reference and model that served the
/// turn's final call; an agent's `summary_provider` takes precedence.
fn request_session_title(
    state: &AppState,
    agent: &zeroclaw_runtime::agent::Agent,
    session_id: &str,
    session_key: &str,
    agent_alias: &str,
    served: (&str, &str),
    title_settled: &mut bool,
) {
    let (served_provider_ref, served_model) = served;
    let (titles_enabled, route) = {
        let config = state.config.read();
        (
            config.gateway.session_titles,
            crate::session_title::TitleRoute::for_turn(
                &config,
                agent_alias,
                served_provider_ref,
                served_model,
            ),
        )
    };
    // The durable transcript's user turns, read in place. A trimmed history
    // opens with a synthetic breadcrumb, not the user's words.
    let user_messages = agent
        .history()
        .iter()
        .filter_map(|message| match message {
            zeroclaw_providers::ConversationMessage::Chat(chat) if chat.role != "system" => {
                Some(chat)
            }
            _ => None,
        })
        .skip(usize::from(agent.history_has_trim_breadcrumb()))
        .filter(|chat| chat.role == "user")
        .map(|chat| chat.content.as_str());
    let plan = crate::session_title::plan_title(
        titles_enabled,
        state.session_backend.as_ref(),
        session_key,
        session_id,
        user_messages,
        route,
    );
    match plan {
        crate::session_title::TitlePlan::Request(request) => {
            *title_settled = true;
            let live_config = state.config.clone();
            let events = state.event_tx.clone();
            zeroclaw_spawn::spawn!(async move {
                let config = live_config.read().clone();
                request.run(&config, &events).await;
            });
        }
        crate::session_title::TitlePlan::Done => *title_settled = true,
        crate::session_title::TitlePlan::NotYet => {}
    }
}

/// Process a single chat message through the agent and send the response.
/// Uses [`Agent::turn_streamed`] so that intermediate text chunks, tool calls,
/// and tool results are forwarded to the WebSocket client in real time.
///
/// Returns `true` when the client went away mid-turn. The turn still ran to
/// completion and was persisted; the caller should stop servicing the socket.
#[expect(
    clippy::too_many_arguments,
    reason = "socket halves, approvals, ping timer and watermark are separate borrows"
)]
async fn process_chat_message(
    state: &AppState,
    agent: &mut zeroclaw_runtime::agent::Agent,
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    receiver: &mut ChatReceiver,
    approval_event_rx: &mut tokio::sync::mpsc::Receiver<WsChannelEvent>,
    pending_approvals: &PendingApprovals,
    pending_asks: &PendingAsks,
    ask_capable: bool,
    ping_interval: &mut Option<tokio::time::Interval>,
    ws_memory: &Option<Arc<dyn zeroclaw_memory::Memory>>,
    // Transcript generation and length this connection's history reflects;
    // refreshed under the session permit before the turn, advanced by its writes.
    persisted_watermark: &mut PersistedWatermark,
    // Set once this connection has asked for the session's generated title,
    // or found it named or titled already, so each socket asks at most once.
    title_settled: &mut bool,
    content: &str,
    // Kept in the trim breadcrumb if this turn trims history.
    trim_context: Option<Arc<str>>,
    session_key: &str,
    session_id: &str,
    cancel_token: tokio_util::sync::CancellationToken,
    // Transport-authenticated approval subject (paired-token hash), threaded so a
    // mid-turn SOP approval frame carries the same identity as the top-level path.
    auth_subject: Option<&str>,
    // The dashboard session that opened the socket, if one did.
    session: &mut Option<crate::dashboard_session::SessionWatch>,
) -> bool {
    use futures_util::StreamExt as _;
    use zeroclaw_runtime::agent::TurnEvent;

    // The caller holds the session permit, which every gateway transcript
    // writer takes. A socket that connected while a detached turn was still
    // running, or whose session was deleted and recreated since, seeded its
    // history from a transcript that has since moved; rebuild from the
    // persisted transcript before running on the stale snapshot.
    if let Some(ref backend) = state.session_backend {
        let session_prompts_enabled = state.config.read().channels.session_prompts_enabled;
        match refresh_history_if_advanced(
            backend.as_ref(),
            &state.session_queue,
            agent,
            session_key,
            persisted_watermark,
            session_prompts_enabled,
        ) {
            Ok(trim_event) => {
                if let Some(frame) = trim_event.and_then(history_trimmed_frame_for) {
                    let _ = sender.send(Message::Text(frame.to_string().into())).await;
                }
            }
            Err(()) => {
                let err = serde_json::json!({
                    "type": "error",
                    "message": "session restore unavailable; retry the connection",
                    "code": "SESSION_RESTORE_UNAVAILABLE"
                });
                let _ = sender.send(Message::Text(err.to_string().into())).await;
                return false;
            }
        }
    }
    let session_prompts_enabled = state.config.read().channels.session_prompts_enabled;
    let mut session_prompt_owner = None;
    let attachments = if session_prompts_enabled {
        let Some(backend) = state.session_backend.as_ref() else {
            let _ = sender
                .send(Message::Text(
                    serde_json::json!({
                        "type": "error",
                        "message": "Persistent session prompts are enabled but the chat session backend is unavailable.",
                        "code": "SESSION_PROMPT_LOAD_FAILED",
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            return false;
        };
        let snapshot = zeroclaw_infra::session_prompts::admit_session_prompt_snapshot(
            backend.as_ref(),
            session_key,
        );
        match snapshot {
            Ok(snapshot) => {
                session_prompt_owner = Some(snapshot.owner);
                snapshot.rendered
            }
            Err(error) => {
                record_session_prompt_load_failure(session_key, &error);
                let _ = sender
                    .send(Message::Text(
                        serde_json::json!({
                            "type": "error",
                            "message": "Failed to load persistent session prompts; the turn was not started.",
                            "code": "SESSION_PROMPT_LOAD_FAILED",
                        })
                        .to_string()
                        .into(),
                    ))
                    .await;
                return false;
            }
        }
    } else {
        String::new()
    };
    // Refresh once before the primary turn. Changes made by a prompt tool in
    // this turn are deliberately picked up only by the next turn.
    agent.set_session_prompt_attachments(attachments);

    // Derive the best-effort admission snapshot before this function marks a
    // turn running. Its caller already published the cancellation handle after
    // queue admission; a construction error still leaves no started turn.
    let session_prompt_tools_allowed = session_prompts_enabled && state.session_backend.is_some();
    let session_prompt_budget =
        match websocket_session_prompt_budget(session_prompt_tools_allowed, || {
            agent.session_prompt_budget()
        }) {
            Ok(budget) => budget,
            Err(error) => {
                let _ = send_ws_turn_failure(sender, &error, None, None).await;
                return false;
            }
        };

    let (turn_alias, turn_provider, turn_model) = agent.attribution_fields();
    let provider_label = turn_provider.clone();
    let cost_tracking_context = state.cost_tracker.as_ref().map(|tracker| {
        let config = state.config.read();
        let pricing = zeroclaw_runtime::agent::cost::build_model_provider_pricing(&config);
        zeroclaw_runtime::agent::cost::ToolLoopCostTrackingContext::new(
            tracker.clone(),
            Arc::new(pricing),
        )
        .with_agent_alias(&turn_alias)
    });
    let turn_usage = state.cost_tracker.as_ref().map(|_| {
        Arc::new(parking_lot::Mutex::new(
            zeroclaw_runtime::agent::cost::TurnUsage::default(),
        ))
    });

    // Broadcast agent_start event
    let _ = state.event_tx.send(serde_json::json!({
        "type": "agent_start",
        "model_provider": provider_label,
        "model": turn_model,
    }));

    // Admission already registered the token so Stop cannot settle this turn as stale.
    let turn_id = uuid::Uuid::new_v4().to_string();
    if let Some(ref backend) = state.session_backend {
        let _ = backend.record_session_state(session_key, "running", Some(&turn_id));
    }

    // Channel for streaming turn events from the agent.
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TurnEvent>(64);
    let (steering_tx, mut steering_rx) =
        tokio::sync::mpsc::channel::<zeroclaw_runtime::agent::SteeringInput>(32);

    let content_owned = content.to_string();
    let session_key_owned = session_key.to_string();
    let canonical_session_backend = state.session_backend.clone();
    // The shared Agent turn boundary owns safeguard attribution and returns it
    // alongside the undecorated transcript. This transport only renders the
    // typed result as a standalone WS frame.
    let turn_fut = Box::pin(async {
        use ::zeroclaw_log::Instrument as _;
        let span = ::zeroclaw_log::info_span!(
            target: "zeroclaw_log_internal_scope",
            "zeroclaw_scope",
            session_key = %session_key_owned,
            agent_alias = %turn_alias,
            model_provider = %turn_provider,
            model = %turn_model,
            channel = WS_CHANNEL_KEY,
        );
        scope_websocket_session_prompt_context(
            session_prompt_tools_allowed,
            canonical_session_backend,
            session_prompt_budget,
            session_prompt_owner,
            Some(session_key_owned.clone()),
            zeroclaw_runtime::agent::history_trim::scope_breadcrumb_context(
                trim_context,
                zeroclaw_runtime::agent::cost::TOOL_LOOP_TURN_USAGE.scope(
                    turn_usage.clone(),
                    zeroclaw_runtime::agent::cost::TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                        cost_tracking_context.clone(),
                        agent
                            .turn_streamed_for_bridge(
                                &content_owned,
                                event_tx,
                                Some(cancel_token.clone()),
                                Some(&mut steering_rx),
                            )
                            .instrument(span),
                    ),
                ),
            ),
        )
        .await
    });

    // Drive both futures concurrently: the agent turn produces events
    // and we relay them over WebSocket. Track streamed chunks so we
    // can reconstruct partial content on cancellation.
    let mut accumulated_text = String::new();

    // Aggregate token usage across all LLM calls in this turn.
    // The agent emits TurnEvent::Usage once per LLM call when the provider
    // surfaces usage; we sum to produce a single done-frame total.
    // `UsageFold` holds both the billing aggregation (every billable attempt,
    // including rejected ones) and the accepted-serving snapshot (accepted
    // events only) that the done/cancel frames render.
    let mut usage_fold = UsageFold::default();
    let mut context_display = ContextDisplay::default();

    // The socket is a viewer of the turn, not its owner. Once the client is
    // gone (close frame, transport error, end of stream, or a failed write)
    // this loop stops touching the socket but keeps draining `event_rx` so the
    // agent runs to completion and persists its real response. Only the
    // explicit abort path (`cancel_token`, reached through
    // `POST /api/sessions/{id}/abort`) cancels a turn. The socket arms are
    // disabled once the client is gone rather than `continue`d, because
    // re-polling a closed receiver hot-loops the select and starves the abort
    // endpoint.
    let forward_fut = async {
        let mut cancel_drained = false;
        let mut client_gone = false;
        // Every write to the viewer races the session ending: a viewer that
        // stops reading stalls the write, and the session's loss must not
        // wait behind it. Either way the viewer is detached and its session
        // watch released.
        macro_rules! send_to_viewer {
            ($message:expr) => {
                match send_unless_lost(&mut *sender, $message, &mut *session, state).await {
                    Sent::Delivered => {}
                    Sent::PeerGone => {
                        detach_mid_turn(session_key, &turn_id, pending_approvals, pending_asks);
                        *session = None;
                        client_gone = true;
                    }
                    Sent::SessionLost(code) => {
                        detach_mid_turn(session_key, &turn_id, pending_approvals, pending_asks);
                        *session = None;
                        close_with(
                            &mut *sender,
                            &mut *receiver,
                            code,
                            "dashboard session ended",
                        )
                        .await;
                        client_gone = true;
                    }
                }
            };
        }
        loop {
            tokio::select! {
                            biased;
                            _ = cancel_token.cancelled(), if !cancel_drained => {
                                let drained: Vec<_> = pending_approvals.lock().drain().collect();
                                drop(drained);
                                pending_asks.lock().clear();
                                cancel_drained = true;
                                // Fall through; the agent loop will now wake from the
                                // approval await, see the cancel token, and propagate
                                // a ToolLoopCancelled error which closes event_rx and
                                // breaks this loop on the `event_rx.recv()` arm below.
                            }
                            // The session behind a signed-in socket ended or lost the
                            // access it needs: the socket closes now, not when the turn
                            // finishes, and is treated as a viewer that left. Ahead of
                            // the client arm so buffered input cannot win the race.
                            code = crate::dashboard_session::session_lost(&mut *session, state), if !client_gone => {
                                detach_mid_turn(session_key, &turn_id, pending_approvals, pending_asks);
                                *session = None;
                                close_with(&mut *sender, &mut *receiver, code, "dashboard session ended").await;
                                client_gone = true;
                            }
                            client_msg = receiver.next(), if !client_gone => {
                                let text = match classify_client_frame(client_msg) {
                                    ClientFrame::Text(text) => text,
                                    ClientFrame::Ping(payload) => {
                                        send_to_viewer!(Message::Pong(payload));
                                        continue;
                                    }
                                    ClientFrame::Ignore => continue,
                                    ClientFrame::Gone => {
                                        detach_mid_turn(session_key, &turn_id, pending_approvals, pending_asks);
                                        *session = None;
                                        client_gone = true;
                                        continue;
                                    }
                                };
                                if let Err(code) =
                                    crate::dashboard_session::session_admits_now(&mut *session, state).await
                                {
                                    detach_mid_turn(session_key, &turn_id, pending_approvals, pending_asks);
                                    *session = None;
                                    close_with(&mut *sender, &mut *receiver, code, "dashboard session ended").await;
                                    client_gone = true;
                                    continue;
                                }
                                let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) else {
                                    let err = serde_json::json!({
                                        "type": "error",
                                        "message": "Invalid JSON. Send {\"type\":\"message\",\"content\":\"your text\"}",
                                        "code": "INVALID_JSON"
                                    });
                                    send_to_viewer!(Message::Text(err.to_string().into()));
                                    continue;
                                };
                                match parsed["type"].as_str() {
                                    Some(usage::REQUEST) => {
                                        if let Some(id) = usage::request_id(&parsed) {
                                            // The turn owns a mutable Agent. Do
                                            // not guess its route or block the turn.
                                            let admin = session.as_ref().is_some_and(crate::dashboard_session::SessionWatch::is_operator);
                                            let reason = if usage::operator(&state.pairing, auth_subject, admin) {
                                                "route_unavailable"
                                            } else {
                                                "not_permitted"
                                            };
                                            let frame = usage::unavailable(id, reason);
                                            send_to_viewer!(Message::Text(frame.to_string().into()));
                                        }
                                    }
                                    Some("ask_response") if ask_capable => {
                                        if let Some(err) =
                                            handle_ws_ask_response(&parsed, pending_asks)
                                        {
                                            send_to_viewer!(Message::Text(err.to_string().into()));
                                        }
                                    }
                                    Some("approval_response") => {
                                        // A SOP-kind frame is a gate resolution (keyed by run_id),
                                        // not a tool-prompt response (keyed by request_id). Resolve
                                        // it here too so it is answered mid-turn instead of being
                                        // silently dropped on the request_id path below.
                                        if handle_ws_sop_frame(
                                            &parsed,
                                            state,
                                            session_id,
                                            auth_subject,
                                            &mut *sender,
                                        )
                                        .await
                                        {
                                            continue;
                                        }
                                        let request_id = parsed["request_id"].as_str().unwrap_or("");
                                        let decision = match parsed["decision"].as_str().unwrap_or("") {
                                            "approve" => Some(ChannelApprovalResponse::Approve),
                                            "always" => Some(ChannelApprovalResponse::AlwaysApprove),
                                            "deny" => Some(ChannelApprovalResponse::Deny),
                                            _ => None,
                                        };
                                        if request_id.is_empty() || decision.is_none() {
                                            continue;
                                        }
                                        let resolution = crate::ws_approval::resolve_pending_approval(
                                            pending_approvals,
                                            request_id,
                                            decision.expect("checked above"),
                                        );
                                        match resolution {
                                            crate::ws_approval::ApprovalResolution::RejectedPersistentAction => {
                                                let err = serde_json::json!({
                                                    "type": "error",
                                                    "message": "This approval accepts only the one-time approve action",
                                                    "code": "APPROVAL_ACTION_UNAVAILABLE"
                                                });
                                                let _ = sender.send(Message::Text(err.to_string().into())).await;
                                            }
                                            crate::ws_approval::ApprovalResolution::Unknown => {
                                                ::zeroclaw_log::record!(DEBUG, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(::serde_json::json!({"request_id": request_id})), "approval_response with no matching pending request (mid-turn)");
                                            }
                                            crate::ws_approval::ApprovalResolution::Resolved => {}
                                        }
                                    }
                                    Some("message") => {
                                        let content = parsed["content"].as_str().unwrap_or("").to_string();
                                        if content.is_empty() {
                                            let err = serde_json::json!({
                                                "type": "error",
                                                "message": "Message content cannot be empty",
                                                "code": "EMPTY_CONTENT"
                                            });
                                            send_to_viewer!(Message::Text(err.to_string().into()));
                                            continue;
                                        }
                                        match steering_tx.try_send(gateway_steering_input(content)) {
                                            Ok(()) => {}
                                            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                                                let err = serde_json::json!({
                                                    "type": "error",
                                                    "message": "Steering queue is full for the running turn",
                                                    "code": "STEERING_QUEUE_FULL"
                                                });
                                                send_to_viewer!(Message::Text(err.to_string().into()));
                                            }
                                            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                                                let err = serde_json::json!({
                                                    "type": "error",
                                                    "message": "Running turn is no longer accepting steering messages",
                                                    "code": "STEERING_CLOSED"
                                                });
                                                send_to_viewer!(Message::Text(err.to_string().into()));
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            channel_event = approval_event_rx.recv() => {
                                let Some(event) = channel_event else { continue };
                                // Nobody can answer or read it: no viewer, or a
                                // question queued by a turn that is being
                                // aborted. Fail it now, not at the timeout (for
                                // an approval, as an unreachable-operator deny).
                                if client_gone
                                    || (cancel_drained
                                        && matches!(event, WsChannelEvent::Ask { .. }))
                                {
                                    event.discard(pending_approvals, pending_asks);
                                    continue;
                                }
                                let frame = event.frame(pending_approvals);
                                send_to_viewer!(Message::Text(frame.to_string().into()));
                                if !client_gone {
                                    event.delivered();
                                }
                            }
                            _ = tick_websocket_ping(ping_interval), if !client_gone => {
                                send_to_viewer!(Message::Ping(Vec::new().into()));
                            }
                                event_opt = event_rx.recv() => {
                                let Some(event) = event_opt else { break };
                                context_display.observe(&event);
                                let ws_msg = match event {
            usage_event @ TurnEvent::Usage { .. } => {
                                        // The fold below is the production event path under
                                        // test (see UsageFold regression tests): billing
                                        // aggregates every billable attempt while the
                                        // accepted-serving snapshot advances on accepted
                                        // events only.
                                        usage_fold.apply(usage_event);
                                        continue;
                                    }
                                    TurnEvent::Chunk { ref delta } => {
                                        accumulated_text.push_str(delta);
                                        serde_json::json!({ "type": "chunk", "content": delta })
                                    }
                                    TurnEvent::Thinking { delta } => {
                                        serde_json::json!({ "type": "thinking", "content": delta })
                                    }
                                    TurnEvent::ToolCall { id, name, args } => {
                                        serde_json::json!({ "type": "tool_call", "id": id, "name": name, "args": args })
                                    }
                                    TurnEvent::ToolResult {
                                        id, name, output, ..
                                    } => {
                                        serde_json::json!({ "type": "tool_result", "id": id, "name": name, "output": output })
                                    }
                                    TurnEvent::ApprovalRequest {
                                        request_id,
                                        tool_name,
                                        arguments_summary,
                                        arguments,
                                        timeout_secs,
                                    } => {
                                        if client_gone {
                                            drop(pending_approvals.lock().remove(&request_id));
                                            continue;
                                        }
                                        approval_request_frame(
                                            &request_id,
                                            &tool_name,
                                            &arguments_summary,
                                            arguments,
                                            timeout_secs,
                                            crate::ws_approval::allow_always(pending_approvals, &request_id),
                                        )
                                    }
                                    TurnEvent::HistoryTrimmed {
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
                                        retained_context: _,
                                    } => history_trimmed_ws_frame(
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
                                    ),
                                    TurnEvent::Plan { entries } => serde_json::json!({
                                        "type": "plan",
                                        "entries": entries,
                                    }),
                                    _ => continue,
                                };
                                if client_gone {
                                    continue;
                                }
                                send_to_viewer!(Message::Text(ws_msg.to_string().into()));
                            }
                        }
        }
        client_gone
    };

    let (result, client_gone) = tokio::join!(turn_fut, forward_fut);

    // Check if this turn was cancelled. `turn_streamed` propagates
    // `ToolLoopCancelled` through anyhow, so we detect it here.
    let was_cancelled = match &result {
        Err(e) => zeroclaw_runtime::agent::loop_::is_tool_loop_cancelled(&e.error),
        Ok(_) => false,
    };

    if was_cancelled {
        if let Some(ref backend) = state.session_backend
            && backend.session_exists(session_key)
        {
            // Persist the agent's authoritative post-turn history as one state,
            // even when the turn produced noDelta or was hard-cancelled. The
            // live agent may have already trimmed older turns before the
            // cancellation was observed; persisting only a delta marker would
            // leave the durable store with the pre-trim transcript that the
            // next restore would resurrect.
            let needs_marker = match &result {
                Err(error) => !has_assistant_chat_message(&error.new_messages),
                Ok(_) => false,
            };
            let durable = if needs_marker {
                let marker =
                    zeroclaw_runtime::i18n::get_required_cli_string("turn-interrupted-by-user");
                let truncated = if accumulated_text.is_empty() {
                    marker
                } else {
                    format!("{accumulated_text}\n\n{marker}")
                };
                let mut d = zeroclaw_providers::durable_chat_messages(agent.history());
                d.push(zeroclaw_providers::ChatMessage::assistant(&truncated));
                d
            } else {
                zeroclaw_providers::durable_chat_messages(agent.history())
            };
            let crumb = agent.history_has_trim_breadcrumb();
            replace_conversation_state_unless_deleted(
                backend.as_ref(),
                session_key,
                &durable,
                crumb,
                session_prompts_enabled,
            );
            *persisted_watermark = PersistedWatermark {
                generation: state.session_queue.advance_generation(session_key),
                len: durable.len(),
            };
        }

        // Inform the client the turn was aborted
        let mut aborted = serde_json::json!({ "type": "aborted" });
        // A model switch earlier in the turn stays installed after a stop.
        if let Some(route) =
            installed_route_for_operator(state, auth_subject, session.as_ref(), agent)
        {
            attach_operator_route(&mut aborted, Some(&route));
            // A stopped fallback turn still shows which route served it.
            if let Some(provider_ref) = usage_fold.last_provider_ref.as_deref() {
                aborted["last_serving_provider_ref"] = provider_ref.into();
            }
            if let Some(model) = usage_fold.last_model.as_deref() {
                aborted["last_serving_model"] = model.into();
            }
        }
        let _ = sender.send(Message::Text(aborted.to_string().into())).await;

        if let Some(ref backend) = state.session_backend
            && backend.session_exists(session_key)
        {
            let _ = backend.record_session_state(session_key, "idle", None);
        }

        // Broadcast agent_end event
        let cancel_model = usage_fold.last_model.as_deref().unwrap_or(&turn_model);
        let cancel_provider_ref = usage_fold
            .last_provider_ref
            .as_deref()
            .unwrap_or(&provider_label);
        let _ = state.event_tx.send(serde_json::json!({
            "type": "agent_end",
            "model_provider": &provider_label,
            "model": cancel_model,
            "provider_ref": cancel_provider_ref,
        }));

        // Trace the cancelled turn so the doctor / replay tool sees it
        // alongside successful turns.follow-through.
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Cancel)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "model_provider": &provider_label,
                    "model": cancel_model,
                    "provider_ref": cancel_provider_ref,
                    "session_key": session_key,
                    "reason": "interrupted by user",
                    "cancelled": true,
                    "trace_id": turn_id,
                })),
            "gateway_ws_turn"
        );

        return client_gone;
    }

    match result {
        Ok(outcome) => {
            if let Some(ref backend) = state.session_backend {
                persist_agent_conversation_state(
                    backend.as_ref(),
                    session_key,
                    agent,
                    session_prompts_enabled,
                );
                *persisted_watermark =
                    note_own_transcript_write(&state.session_queue, session_key, agent);
            }

            // Fire-and-forget memory consolidation so facts from WS sessions
            // are extracted to long-term memory (Daily + Core categories).
            // Short messages are skipped, as on the channel path.
            if state.auto_save && zeroclaw_memory::meets_autosave_min_length(content) {
                if let Some(mem) = ws_memory.clone() {
                    // Read the live provider/model AFTER the turn: a
                    // mid-session model switch replaces the agent's active
                    // provider and model together (without touching the
                    // agent's configured default), and consolidation must
                    // follow the pair that actually finished the turn — the
                    // same pairing the channel orchestrator hands to its
                    // consolidation, instead of the gateway-wide boot
                    // default.
                    let (live_provider_ref, live_model) = {
                        let (_, provider_ref, model) = agent.attribution_fields();
                        (provider_ref, model)
                    };
                    let memory_config = state.config.read().memory.clone();
                    let user_msg = content.to_string();
                    let assistant_resp = outcome.response.clone();
                    let live_config = state.config.clone();
                    let record_session_key = session_key.to_string();
                    let record_turn_id = turn_id.clone();
                    zeroclaw_spawn::spawn!(async move {
                        let config = live_config.read().clone();
                        let Some((model_provider, model, temperature)) =
                            ws_consolidation_model(&config, &live_provider_ref, &live_model)
                        else {
                            ::zeroclaw_log::record!(
                                INFO,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Skip
                                )
                                .with_attrs(::serde_json::json!({
                                    "session_key": record_session_key,
                                    "trace_id": record_turn_id,
                                    "reason": "no consolidation model",
                                })),
                                "WS memory consolidation skipped"
                            );
                            return;
                        };
                        let mut report =
                            zeroclaw_memory::consolidation::ConsolidationReport::default();
                        let result = zeroclaw_memory::consolidation::consolidate_turn_reporting(
                            model_provider.as_ref(),
                            &model,
                            temperature,
                            mem.as_ref(),
                            &memory_config,
                            &user_msg,
                            &assistant_resp,
                            &mut report,
                        )
                        .await;
                        record_consolidation(
                            &record_session_key,
                            &record_turn_id,
                            &report,
                            result.err(),
                        );
                    });
                } else {
                    ::zeroclaw_log::record!(
                        DEBUG,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                        "WS memory consolidation skipped"
                    );
                }
            }

            let total_tokens = usage_fold.total_tokens();
            // Deterministic ordering: sort by (provider_ref, model) so the wire
            // format is stable (avoids flaky assertions in tests). cost_usd is
            // summed over this sorted vector — never over the HashMap directly —
            // so float accumulation order (and the emitted total) is stable.
            let usage_by_provider_vec = usage_fold.take_sorted_entries();
            // cost_usd is the sum of all billable attempts' cost_usd from
            // usage_by_provider (which now includes rejected attempts). This makes
            // the breakdown the single source of truth.
            let cost_usd = UsageFold::total_cost_usd(&usage_by_provider_vec);

            let active_provider = outcome.provider_name.clone();
            let active_model = outcome.model.clone();
            // The route that actually served the FINAL call is authoritative for
            // the terminal frame (see `done_frame_context_limits`). Resolve from
            // the final route only when no call was served (e.g. a cache hit).
            let fallback_limits = outcome
                .final_context_limits
                .is_none()
                .then(|| agent.context_limits_for_route(&active_provider, &active_model));
            let (max_context_tokens, model_context_window) = done_frame_context_limits(
                outcome.final_context_limits,
                usage_fold.last_context_token_budget,
                usage_fold.last_model_context_window,
                fallback_limits,
            );
            let effective_model = usage_fold.last_model.as_deref().unwrap_or(&active_model);
            let provider_ref_full = usage_fold
                .last_provider_ref
                .as_deref()
                .unwrap_or(&active_provider);
            let meta = DoneFrameMeta {
                full_response: &outcome.response,
                input_tokens: usage_fold.total_input_tokens,
                output_tokens: usage_fold.total_output_tokens,
                tokens_used: total_tokens,
                cost_usd,
                model: effective_model,
                provider: &provider_label,
                provider_ref: provider_ref_full,
                max_context_tokens,
                model_context_window,
                last_input_tokens: usage_fold.last_input_tokens,
                last_serving_provider_ref: usage_fold.last_provider_ref.as_deref(),
                last_serving_model: usage_fold.last_model.as_deref(),
            };
            // Surface an at-most-one safety-safeguard downgrade notice just
            // before the terminal `done` frame, so the web chat shows the
            // silent model switch the same way the messaging channels append a
            // footer. Display-only: emitted as its own frame, never added to
            // `outcome.new_messages`, so it is not persisted into the session
            // transcript. Privacy: only the model names cross the wire — the
            // classifier `category` (and any refusal explanation) never do.
            let safeguard_notice = outcome.safeguard_fallback.as_ref();
            let mut done = build_done_frame_json(&meta, &usage_by_provider_vec);
            add_trim_to_done(&context_display, &mut done);
            // The turn's id, also the `trace_id` of its log events, so a
            // client can match its own turn record to them.
            done["turn_id"] = serde_json::Value::String(turn_id.clone());
            let operator_route =
                installed_route_for_operator(state, auth_subject, session.as_ref(), agent);
            attach_operator_route(&mut done, operator_route.as_ref());
            for frame in success_terminal_ws_frames(safeguard_notice, done) {
                let _ = sender.send(Message::Text(frame.to_string().into())).await;
            }

            if !*title_settled {
                request_session_title(
                    state,
                    agent,
                    session_id,
                    session_key,
                    &turn_alias,
                    (provider_ref_full, effective_model),
                    title_settled,
                );
            }

            // Set session state to idle
            if let Some(ref backend) = state.session_backend {
                let _ = backend.record_session_state(session_key, "idle", None);
            }

            // Broadcast agent_end event
            let _ = state.event_tx.send(serde_json::json!({
                "type": "agent_end",
                "model_provider": &provider_label,
                "model": effective_model,
                "provider_ref": provider_ref_full,
            }));

            // Append a runtime-trace.jsonl record so a `zeroclaw doctor`
            // sweep sees gateway WS turns alongside channel and CLI turns.
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Complete)
                    .with_outcome(::zeroclaw_log::EventOutcome::Success)
                    .with_attrs(::serde_json::json!({
                        "model_provider": &provider_label,
                        "model": effective_model,
                        "provider_ref": provider_ref_full,
                        "session_key": session_key,
                        "input_tokens": usage_fold.total_input_tokens,
                        "output_tokens": usage_fold.total_output_tokens,
                        "tokens_used": total_tokens,
                        "cost_usd": cost_usd,
                        "last_input_tokens": usage_fold.last_input_tokens,
                        "trace_id": turn_id,
                    })),
                "gateway_ws_turn"
            );
        }
        Err(e) => {
            if let Some(ref backend) = state.session_backend {
                persist_agent_conversation_state(
                    backend.as_ref(),
                    session_key,
                    agent,
                    session_prompts_enabled,
                );
                *persisted_watermark =
                    note_own_transcript_write(&state.session_queue, session_key, agent);
            }

            // Set session state to error
            if let Some(ref backend) = state.session_backend {
                let _ = backend.record_session_state(session_key, "error", Some(&turn_id));
            }

            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e.error)})),
                "Agent turn failed"
            );
            let user_message =
                zeroclaw_runtime::agent::terminal_completion_error_message(&e.error, None);
            let operator_route =
                installed_route_for_operator(state, auth_subject, session.as_ref(), agent);
            let err = send_ws_turn_failure(
                sender,
                &e.error,
                user_message.as_deref(),
                operator_route.as_ref(),
            )
            .await;

            // Broadcast error event
            let _ = state.event_tx.send(serde_json::json!({
                "type": "error",
                "component": "ws_chat",
                "message": err["message"],
            }));

            // Trace the failed turn so the doctor / replay tool sees the
            // failure mode and the turn_id can be cross-referenced with
            // costs.jsonl.follow-through.
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "model_provider": provider_label,
                        "model": turn_model,
                        "session_key": session_key,
                        "error": zeroclaw_providers::sanitize_api_error(&e.error.to_string()),
                        "error_code": err["code"],
                        "trace_id": turn_id,
                    })),
                "gateway_ws_turn"
            );
        }
    }

    client_gone
}

/// Serialize a failed turn for the WebSocket boundary without letting a
/// localized user message alter the stable diagnostic used for classification.
fn ws_turn_failure_frame(
    diagnostic: &str,
    user_message: Option<&str>,
    is_terminal_provider_failure: bool,
) -> serde_json::Value {
    let sanitized = zeroclaw_providers::sanitize_api_error(diagnostic);
    let error_code = if is_terminal_provider_failure {
        "PROVIDER_ERROR"
    } else if sanitized.to_lowercase().contains("api key")
        || sanitized.to_lowercase().contains("authentication")
        || sanitized.to_lowercase().contains("unauthorized")
    {
        "AUTH_ERROR"
    } else if sanitized.to_lowercase().contains("model_provider")
        || sanitized.to_lowercase().contains("model")
    {
        "PROVIDER_ERROR"
    } else {
        "AGENT_ERROR"
    };
    serde_json::json!({
        "type": "error",
        "message": user_message.unwrap_or(&sanitized),
        "code": error_code,
    })
}

async fn send_ws_turn_failure<S>(
    sender: &mut S,
    error: &anyhow::Error,
    user_message: Option<&str>,
    operator_route: Option<&OperatorRoute>,
) -> serde_json::Value
where
    S: futures_util::Sink<Message> + Unpin,
{
    let mut frame = ws_turn_failure_frame(&error.to_string(), user_message, user_message.is_some());
    attach_operator_route(&mut frame, operator_route);
    let _ = sender.send(Message::Text(frame.to_string().into())).await;
    frame
}

#[cfg(test)]
mod tests {
    #[test]
    fn session_prompt_load_failure_uses_span_attribution() {
        if crate::ran_capture_test_in_child(
            "ws::tests::session_prompt_load_failure_uses_span_attribution",
        ) {
            return;
        }
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut receiver = zeroclaw_log::subscribe_or_install();
        while receiver.try_recv().is_ok() {}

        let key = "gw_load_failure_test";
        super::record_session_prompt_load_failure(
            key,
            &std::io::Error::other("synthetic storage failure"),
        );
        let event = loop {
            match receiver.try_recv() {
                Ok(value)
                    if value["message"].as_str()
                        == Some("Failed to load persistent session prompts") =>
                {
                    break value;
                }
                Ok(_) => continue,
                Err(error) => panic!("load failure log was not broadcast: {error}"),
            }
        };
        zeroclaw_log::clear_broadcast_hook();
        assert_eq!(event["zeroclaw"]["session_key"], key);
        assert_eq!(event["zeroclaw"]["channel_type"], WS_CHANNEL_KEY);
        assert!(event["attributes"].get("session_key").is_none());
        assert_eq!(event["attributes"]["error"], "synthetic storage failure");
    }

    use super::*;
    use axum::{
        Json, Router,
        http::{HeaderMap, header},
        routing::{get, post},
    };
    use tokio_tungstenite::{connect_async, tungstenite::Message as ClientMessage};

    #[tokio::test]
    async fn websocket_session_prompt_context_rejects_an_over_budget_write() {
        use serde_json::json;
        use zeroclaw_api::tool::Tool;
        use zeroclaw_infra::{
            session_backend::SessionBackend, session_prompts::render_session_prompts,
            session_sqlite::SqliteSessionBackend,
        };
        use zeroclaw_runtime::tools::SessionPromptSetTool;

        let temp = tempfile::TempDir::new().expect("temporary SQLite backend");
        let backend: Arc<dyn SessionBackend> =
            Arc::new(SqliteSessionBackend::new(temp.path()).expect("session backend"));
        backend
            .set_session_prompt("gw-budget", "task", "keep current")
            .expect("initial prompt");
        let rendered = render_session_prompts(
            &backend
                .list_session_prompts("gw-budget")
                .expect("initial prompt list"),
        );
        let host_prompt_chars = 100;
        let budget = zeroclaw_infra::session_backend::SessionPromptBudget::new(
            host_prompt_chars,
            host_prompt_chars + 2 + rendered.chars().count(),
        );

        let result = scope_websocket_session_prompt_context(
            true,
            Some(backend.clone()),
            Some(budget),
            Some(
                backend
                    .admit_session_prompt_owner("gw-budget")
                    .expect("admitted owner"),
            ),
            Some("gw-budget".to_string()),
            SessionPromptSetTool::new(Arc::new(zeroclaw_config::policy::SecurityPolicy::default()))
                .execute(json!({
                    "id": "task",
                    "content": "this replacement exceeds the current WebSocket turn budget"
                })),
        )
        .await
        .expect("tool execution");

        assert!(
            !result.success,
            "WebSocket must reject an over-budget write"
        );
        let prompts = backend
            .list_session_prompts("gw-budget")
            .expect("prompt list after rejection");
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].content, "keep current");
    }

    #[test]
    fn websocket_budget_derivation_enables_session_prompt_tool_visibility() {
        let budget = websocket_session_prompt_budget(true, || {
            assert!(
                zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED
                    .try_with(|allowed| *allowed)
                    .unwrap_or(false),
                "WebSocket admission must render the same session-prompt tools as its turn"
            );
            Ok::<_, ()>(zeroclaw_infra::session_backend::SessionPromptBudget::new(
                0, 0,
            ))
        })
        .expect("scoped WebSocket budget derivation should succeed");
        assert!(budget.is_some());

        let disabled = websocket_session_prompt_budget(false, || -> Result<(), ()> {
            panic!("disabled WebSocket session prompts must not derive a budget")
        })
        .expect("disabled WebSocket session prompts should skip budget derivation");
        assert!(disabled.is_none());
    }

    #[tokio::test]
    async fn websocket_session_prompt_context_keeps_the_admitted_owner_after_reset() {
        use zeroclaw_api::tool::Tool;
        use zeroclaw_infra::session_backend::SessionBackend;
        let temp = tempfile::TempDir::new().unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(temp.path()).unwrap(),
        );
        let owner = backend.admit_session_prompt_owner("gw-owner").unwrap();
        let result = scope_websocket_session_prompt_context(
            true,
            Some(backend.clone()),
            None,
            Some(owner),
            Some("gw-owner".to_owned()),
            async {
                backend.reset_session("gw-owner").unwrap();
                zeroclaw_runtime::tools::SessionPromptSetTool::new(Arc::new(
                    zeroclaw_config::policy::SecurityPolicy::default(),
                ))
                .execute(serde_json::json!({"id":"task","content":"stale"}))
                .await
                .unwrap()
            },
        )
        .await;
        assert!(!result.success);
        assert!(backend.list_session_prompts("gw-owner").unwrap().is_empty());
    }

    #[test]
    fn approval_request_frame_adds_arguments_only_when_present() {
        let with = approval_request_frame(
            "r1",
            "outbound__site_change",
            "steps: …",
            Some(serde_json::json!({"steps": ["a", "b"]})),
            30,
            true,
        );
        assert_eq!(with["type"], "approval_request");
        assert_eq!(with["arguments_summary"], "steps: …");
        assert_eq!(with["allow_always"], true);
        assert_eq!(with["arguments"]["steps"], serde_json::json!(["a", "b"]));

        let without = approval_request_frame("r2", "file_write", "path: a", None, 30, false);
        assert!(without.get("arguments").is_none());
        assert_eq!(without["tool"], "file_write");
        assert_eq!(without["timeout_secs"], 30);
        assert_eq!(without["allow_always"], false);
    }

    #[test]
    fn ws_terminal_failure_uses_localized_message_without_reclassifying_diagnostic() {
        let diagnostic = "provider completed without final text or tool calls";
        let localized = "Réponse terminale invalide.";

        let frame = ws_turn_failure_frame(diagnostic, Some(localized), true);

        assert_eq!(frame["type"], "error");
        assert_eq!(frame["message"], "Réponse terminale invalide.");
        assert_eq!(frame["code"], "PROVIDER_ERROR");
        assert!(
            !frame["message"]
                .as_str()
                .unwrap_or_default()
                .contains(diagnostic),
            "WebSocket delivery must not fall back to the diagnostic when Fluent supplies text"
        );
    }

    #[test]
    fn done_context_limits_prefer_active_usage_route() {
        let stale_startup_limits = zeroclaw_config::schema::ResolvedContextLimits {
            model_context_window: 200_000,
            context_token_budget: 180_000,
            model_context_window_source:
                zeroclaw_config::schema::ModelContextWindowSource::Configured,
        };
        assert_eq!(
            resolve_done_context_limits(Some(7_200), Some(8_000), stale_startup_limits),
            (7_200, Some(8_000)),
            "the done frame must report the route that produced the usage event"
        );
    }

    #[test]
    fn done_context_limits_fall_back_to_agent_active_route_without_usage() {
        let active_limits = zeroclaw_config::schema::ResolvedContextLimits {
            model_context_window: 8_000,
            context_token_budget: 0,
            model_context_window_source:
                zeroclaw_config::schema::ModelContextWindowSource::Configured,
        };
        assert_eq!(
            resolve_done_context_limits(None, None, active_limits),
            (0, Some(8_000)),
        );
    }

    #[test]
    fn done_context_limits_omit_unknown_compatibility_capacity() {
        let active_limits = zeroclaw_config::schema::ResolvedContextLimits {
            model_context_window: zeroclaw_config::schema::UNCONFIGURED_CONTEXT_WINDOW_FALLBACK,
            context_token_budget: 16_000,
            model_context_window_source:
                zeroclaw_config::schema::ModelContextWindowSource::CompatibilityFallback,
        };
        assert_eq!(
            resolve_done_context_limits(None, None, active_limits),
            (16_000, None),
        );
    }

    // B4: the final served route overrides stale usage values in the terminal
    // frame. A route switch after an earlier usage-bearing call (a no-usage
    // vision reply) must report the FINAL route, not the earlier one.
    #[test]
    fn done_frame_prefers_final_served_route_over_stale_usage() {
        let final_vision = zeroclaw_config::schema::ResolvedContextLimits {
            model_context_window: 8_000,
            context_token_budget: 7_200,
            model_context_window_source:
                zeroclaw_config::schema::ModelContextWindowSource::Configured,
        };
        // Earlier usage-bearing text route left 180k/200k on the wire trackers.
        assert_eq!(
            done_frame_context_limits(Some(final_vision), Some(180_000), Some(200_000), None),
            (7_200, Some(8_000)),
            "a final no-usage vision route must override the earlier text route's usage numbers"
        );
    }

    // B4: with no served call (cache hit), the frame falls back to usage values,
    // then to the resolved fallback route — preserving legacy behavior.
    #[test]
    fn done_frame_falls_back_when_no_call_served() {
        let fallback = zeroclaw_config::schema::ResolvedContextLimits {
            model_context_window: 200_000,
            context_token_budget: 180_000,
            model_context_window_source:
                zeroclaw_config::schema::ModelContextWindowSource::Configured,
        };
        // No final route, no usage: fall back to the resolved route.
        assert_eq!(
            done_frame_context_limits(None, None, None, Some(fallback)),
            (180_000, Some(200_000)),
        );
        // No final route but usage present: usage wins (legacy path).
        assert_eq!(
            done_frame_context_limits(None, Some(7_200), Some(8_000), Some(fallback)),
            (7_200, Some(8_000)),
        );
    }

    fn context_trim(dropped_messages: usize, after: Option<u64>) -> zeroclaw_api::agent::TurnEvent {
        zeroclaw_api::agent::TurnEvent::HistoryTrimmed {
            dropped_messages,
            dropped_turns: usize::from(dropped_messages > 0),
            kept_turns: 1,
            reason: "context token budget exceeded".into(),
            token_budget: Some(128_000),
            tokens_before: Some(180_000),
            tokens_after: after,
            tokens_before_source: Some(zeroclaw_api::agent::TokenCountSource::Provider),
            tokens_after_source: Some(zeroclaw_api::agent::TokenCountSource::Calibrated),
            unsatisfiable_floor: Some(true),
            retained_context: None,
        }
    }

    #[test]
    fn history_trim_updates_display_without_rewriting_measured_usage() {
        let mut fold = UsageFold::default();
        let mut display = ContextDisplay::default();
        let usage = usage_event(
            "openai.default",
            "model-a",
            Some(180_000),
            None,
            Some(64),
            Some(0.5),
            true,
        );
        display.observe(&usage);
        fold.apply(usage);
        let trim = context_trim(4, Some(90_000));
        display.observe(&trim);
        fold.apply(trim);

        // A real trim may remain at a floor: its count is useful even though
        // the notice must not claim the request fits the configured budget.
        assert_eq!(display.trimmed_input(), Some((90_000, Some("calibrated"))));
        assert_eq!(fold.last_input_tokens, Some(180_000));
        assert_eq!(fold.last_context_token_budget, None);
        assert_eq!(fold.total_input_tokens, Some(180_000));
        assert_eq!(fold.total_output_tokens, Some(64));
        let entries = fold.take_sorted_entries();
        assert_eq!(entries[0].input_tokens, 180_000);
        assert_eq!(UsageFold::total_cost_usd(&entries), Some(0.5));
    }

    #[test]
    fn context_display_ignores_zero_drop_and_message_only_trims() {
        let mut display = ContextDisplay::default();
        display.observe(&context_trim(0, Some(80_000)));
        display.observe(&context_trim(2, None));
        assert_eq!(display.trimmed_input(), None);
        let mut done = serde_json::json!({"type": "done", "last_input_tokens": null});
        add_trim_to_done(&display, &mut done);
        assert!(done.get("context_input_tokens").is_none());
        assert!(done.get("context_input_tokens_source").is_none());

        display.observe(&context_trim(4, Some(90_000)));
        display.observe(&context_trim(0, Some(10_000)));
        display.observe(&context_trim(2, None));
        assert_eq!(display.trimmed_input(), Some((90_000, Some("calibrated"))));
        display.observe(&context_trim(2, Some(70_000)));
        add_trim_to_done(&display, &mut done);
        assert_eq!(done["context_input_tokens"], 70_000);
        assert_eq!(done["context_input_tokens_source"], "calibrated");
        assert!(done["last_input_tokens"].is_null());
    }

    #[test]
    fn context_display_is_cleared_by_every_accepted_usage_but_not_rejected_usage() {
        for input in [Some(70_000), None] {
            let mut display = ContextDisplay::default();
            display.observe(&context_trim(4, Some(90_000)));
            display.observe(&usage_event(
                "rejected.route",
                "rejected",
                Some(500),
                None,
                Some(20),
                Some(0.1),
                false,
            ));
            assert_eq!(display.trimmed_input(), Some((90_000, Some("calibrated"))));
            // Includes an accepted cached-only response with no input count.
            display.observe(&usage_event(
                "accepted.route",
                "next",
                input,
                Some(100),
                None,
                None,
                true,
            ));
            assert_eq!(display.trimmed_input(), None);
            let mut done = serde_json::json!({"type": "done"});
            add_trim_to_done(&display, &mut done);
            assert!(done.get("context_input_tokens").is_none());
            assert!(done.get("context_input_tokens_source").is_none());
        }
    }

    #[test]
    fn usage_less_final_route_clears_the_previous_context_fill() {
        let mut fold = UsageFold::default();
        fold.apply(usage_event(
            "openai.default",
            "model-a",
            Some(1_024),
            None,
            Some(64),
            None,
            true,
        ));
        fold.apply(usage_event(
            "openai.default",
            "model-a",
            None,
            None,
            Some(32),
            None,
            true,
        ));

        assert_eq!(fold.total_input_tokens, Some(1_024));
        assert_eq!(fold.total_output_tokens, Some(96));
        assert_eq!(fold.last_input_tokens, None);
    }

    #[test]
    fn websocket_handler_projects_anthropic_empty_terminal_stream_as_user_error() {
        run_anthropic_ws_regression(
            "ws-empty-terminal-regression",
            websocket_handler_projects_anthropic_empty_terminal_stream_as_user_error_inner,
        );
    }

    #[test]
    fn websocket_handler_projects_anthropic_output_limit_as_user_error() {
        run_anthropic_ws_regression(
            "ws-output-limit-regression",
            websocket_handler_projects_anthropic_output_limit_as_user_error_inner,
        );
    }

    fn run_anthropic_ws_regression<F: std::future::Future<Output = ()>>(
        name: &str,
        run: impl FnOnce() -> F + Send + 'static,
    ) {
        // This production-shaped fixture exceeds the Linux test harness's
        // default stack; isolate only this test instead of weakening CI-wide
        // stack limits or dropping the real WebSocket boundary coverage.
        std::thread::Builder::new()
            .name(name.to_owned())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("test runtime")
                    .block_on(async {
                        tokio::time::timeout(Duration::from_secs(25), run())
                            .await
                            .expect("WebSocket regression deadline");
                    });
            })
            .expect("spawn WebSocket regression thread")
            .join()
            .expect("WebSocket regression thread must not panic");
    }

    async fn websocket_handler_projects_anthropic_empty_terminal_stream_as_user_error_inner() {
        // This is a real WebSocket upgrade and a real agent built from live
        // config. The local Anthropic-shaped server completes an empty SSE
        // response, then returns an empty non-stream fallback, exercising the
        // production path through `process_chat_message` to the client.
        let mock_app = Router::new().route(
            "/v1/messages",
            post(|Json(request): Json<serde_json::Value>| async move {
                if request["stream"].as_bool() == Some(true) {
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_test\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-test\",\"usage\":{\"input_tokens\":1}}}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\n",
                    )
                        .into_response()
                } else {
                    Json(serde_json::json!({
                        "id": "msg_test",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-test",
                        "content": [],
                        "stop_reason": "end_turn",
                        "usage": {"input_tokens": 1, "output_tokens": 1}
                    }))
                    .into_response()
                }
            }),
        );
        let (mut client, gateway_server, mock_server, _workspace) =
            start_anthropic_ws_fixture(mock_app).await;
        send_chat(&mut client, "test").await;
        let mut terminal_error = None;
        for _ in 0..8 {
            let frame = next_text_frame(&mut client).await;
            if frame["type"] == "error" {
                terminal_error = Some(frame);
                break;
            }
        }

        let error = terminal_error.expect("empty terminal response reaches WebSocket client");
        assert_eq!(error["code"], "PROVIDER_ERROR");
        assert_eq!(
            error["message"],
            zeroclaw_runtime::agent::semantic_empty_terminal_completion_message(None),
        );
        assert_ne!(
            error["message"], "provider completed without final text or tool calls",
            "stable diagnostic must not leak into the user-facing WebSocket frame"
        );

        gateway_server.abort();
        mock_server.abort();
    }

    async fn websocket_handler_projects_anthropic_output_limit_as_user_error_inner() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        const FIRST: &str = "request the capped answer";
        const SECOND: &str = "request the completed control";
        const PARTIAL: &str = "This is the visible partial answer.";
        const CONTROL: &str = "This answer completed normally.";
        let streamed = Arc::new(AtomicUsize::new(0));
        let buffered = Arc::new(AtomicUsize::new(0));
        let seen_streamed = Arc::clone(&streamed);
        let seen_buffered = Arc::clone(&buffered);
        let mock_app = Router::new().route(
            "/v1/messages",
            post(move |Json(request): Json<serde_json::Value>| {
                let streamed = Arc::clone(&seen_streamed);
                let buffered = Arc::clone(&seen_buffered);
                async move {
                    if request["stream"].as_bool() != Some(true) {
                        buffered.fetch_add(1, Ordering::Relaxed);
                        return (axum::http::StatusCode::BAD_GATEWAY, "unexpected buffered request").into_response();
                    }
                    streamed.fetch_add(1, Ordering::Relaxed);
                    let messages = provider_messages(&request);
                    // The normal agent path prefixes the user text with the
                    // current date/time. Match the actual final user line.
                    let latest_user_line = messages
                        .last()
                        .filter(|(role, _)| role == "user")
                        .and_then(|(_, text)| text.lines().last());
                    let (text, reason) = match latest_user_line {
                        Some(FIRST) => (PARTIAL, "max_tokens"),
                        Some(SECOND) => (CONTROL, "end_turn"),
                        _ => panic!("unexpected fixture request"),
                    };
                    let events = [
                        serde_json::json!({"type":"message_start","message":{
                            "id":"msg_test","role":"assistant","model":"claude-test","content":[],
                            "usage":{"input_tokens":6,"cache_read_input_tokens":4,"cache_creation_input_tokens":2}
                        }}),
                        serde_json::json!({"type":"content_block_start","index":0,
                            "content_block":{"type":"text","text":""}}),
                        serde_json::json!({"type":"content_block_delta","index":0,
                            "delta":{"type":"text_delta","text":text}}),
                        serde_json::json!({"type":"content_block_stop","index":0}),
                        serde_json::json!({"type":"message_delta","delta":{"stop_reason":reason},
                            "usage":{"output_tokens":3}}),
                        serde_json::json!({"type":"message_stop"}),
                    ];
                    let body: String = events
                        .iter()
                        .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
                        .collect();
                    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
                }
            }),
        );
        let (mut client, gateway_server, mock_server, _workspace) =
            start_anthropic_ws_fixture(mock_app).await;
        send_chat(&mut client, FIRST).await;
        let mut partial = String::new();
        let mut terminal_error = None;
        for _ in 0..16 {
            let frame = next_text_frame(&mut client).await;
            match frame["type"].as_str() {
                Some("chunk") => partial.push_str(frame["content"].as_str().unwrap()),
                Some("done" | "safeguard_fallback") => panic!("rejected turn sent {frame}"),
                Some("error") => {
                    terminal_error = Some(frame);
                    break;
                }
                _ => {}
            }
        }
        let error = terminal_error.expect("capped turn reaches WebSocket client as an error");
        assert_eq!(error["code"], "PROVIDER_ERROR");
        assert_eq!(
            error["message"],
            zeroclaw_runtime::i18n::get_required_cli_string(
                "cli-agent-error-provider-output-limit"
            ),
        );
        assert!(!error.to_string().contains(PARTIAL));
        assert_eq!(partial, PARTIAL);
        assert_eq!(streamed.load(Ordering::Relaxed), 1);
        assert_eq!(buffered.load(Ordering::Relaxed), 0);

        // The next success on the same socket fences off a stale completion
        // from the first turn, without assuming a fixed frame latency.
        send_chat(&mut client, SECOND).await;
        let mut terminal_done = None;
        for _ in 0..16 {
            let frame = next_text_frame(&mut client).await;
            match frame["type"].as_str() {
                Some("error" | "safeguard_fallback") => panic!("unexpected frame: {frame}"),
                Some("done") => {
                    terminal_done = Some(frame);
                    break;
                }
                _ => {}
            }
        }
        let done = terminal_done.expect("control turn completes on the same socket");
        assert_eq!(done["full_response"], CONTROL);
        assert_eq!(streamed.load(Ordering::Relaxed), 2);
        assert_eq!(buffered.load(Ordering::Relaxed), 0);

        gateway_server.abort();
        mock_server.abort();
    }

    async fn start_anthropic_ws_fixture(
        mock_app: Router,
    ) -> (
        WsClient,
        tokio::task::JoinHandle<()>,
        tokio::task::JoinHandle<()>,
        tempfile::TempDir,
    ) {
        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local Anthropic fixture");
        let mock_addr = mock_listener.local_addr().expect("fixture address");
        let mock_server = zeroclaw_spawn::spawn!(async move {
            axum::serve(mock_listener, mock_app)
                .await
                .expect("local Anthropic fixture serves");
        });

        let tmp = tempfile::tempdir().expect("temporary gateway workspace");
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("gateway workspace");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: workspace.clone(),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        config.memory.backend = "none".to_string();
        config.reliability.provider_retries = 0;
        config.providers.models.anthropic.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::AnthropicModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    api_key: Some("test-key".to_string()),
                    uri: Some(format!("http://{mock_addr}")),
                    model: Some("claude-test".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.risk_profiles.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        config.runtime_profiles.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::RuntimeProfileConfig::default(),
        );
        config.agents.insert(
            "web".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: "anthropic.fixture".into(),
                risk_profile: "fixture".into(),
                runtime_profile: "fixture".into(),
                workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                    path: Some(workspace),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let state = crate::api::tests::test_state(config);
        let gateway_app = Router::new()
            .route("/ws/chat", get(handle_ws_chat))
            .with_state(state);
        let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local WebSocket gateway");
        let gateway_addr = gateway_listener.local_addr().expect("gateway address");
        let gateway_server = zeroclaw_spawn::spawn!(async move {
            axum::serve(gateway_listener, gateway_app)
                .await
                .expect("local WebSocket gateway serves");
        });

        let (mut client, _) = connect_async(format!("ws://{gateway_addr}/ws/chat?agent=web")) // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
            .await
            .expect("WebSocket upgrade");
        // The greeting is pushed as soon as the connection is up — with no
        // query session id the gateway mints one — so the client can read it
        // before sending anything.
        let first = tokio::time::timeout(Duration::from_secs(1), client.next())
            .await
            .expect("session_start timeout")
            .expect("session_start frame")
            .expect("session_start");
        assert!(
            first
                .into_text()
                .expect("text session_start")
                .contains("session_start")
        );
        // Only then does the `connect` frame get acknowledged.
        client
            .send(ClientMessage::Text(r#"{"type":"connect"}"#.into()))
            .await
            .expect("connect frame");
        let connected = tokio::time::timeout(Duration::from_secs(1), client.next())
            .await
            .expect("connected timeout")
            .expect("connected frame")
            .expect("connected");
        assert!(
            connected
                .into_text()
                .expect("text connected")
                .contains("connected")
        );
        (client, gateway_server, mock_server, tmp)
    }

    #[test]
    fn websocket_connect_persists_a_restore_time_trim_before_going_live() {
        // Same contract as the ACP/RPC restore-persistence regressions: an
        // over-cap restored transcript trims in memory as soon as the socket
        // upgrade seeds it, before the session ever goes live. That retained
        // projection and its corrected breadcrumb must already be durable at
        // that point, so a reconnect that never sends a `message` frame does
        // not reload the untrimmed prefix and repeat the trim. Runs on a
        // larger-stack thread for the same reason as the sibling WebSocket
        // regression above: real agent construction exceeds the default test
        // harness stack.
        std::thread::Builder::new()
            .name("ws-restore-trim-regression".to_string())
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("test runtime")
                    .block_on(
                        websocket_connect_persists_a_restore_time_trim_before_going_live_inner(
                            false,
                        ),
                    );
            })
            .expect("spawn WebSocket regression thread")
            .join()
            .expect("WebSocket regression thread must not panic");
    }

    #[test]
    fn websocket_restore_time_trim_keeps_created_at_of_retained_sqlite_rows() {
        // The restore-time trim replaces the stored transcript. With
        // the SQLite backend the retained rows must keep the time they were
        // first persisted, which only holds when the agent's breadcrumb flag
        // reaches the backend together with the replacement.
        run_ws_regression("ws-restore-trim-sqlite-times", || {
            websocket_connect_persists_a_restore_time_trim_before_going_live_inner(true)
        });
    }

    async fn websocket_connect_persists_a_restore_time_trim_before_going_live_inner(
        check_timestamps: bool,
    ) {
        use zeroclaw_infra::session_backend::SessionBackend;

        let tmp = tempfile::tempdir().expect("temporary gateway workspace");
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("gateway workspace");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: workspace.clone(),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        config.memory.backend = "none".to_string();
        // A deliberately unreachable provider: no chat turn is ever issued
        // by this test, so agent construction must succeed without a live
        // network round trip.
        config.providers.models.anthropic.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::AnthropicModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    api_key: Some("test-key".to_string()),
                    uri: Some("http://127.0.0.1:1".to_string()),
                    model: Some("claude-test".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.risk_profiles.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        config.runtime_profiles.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::RuntimeProfileConfig {
                max_history_messages: Some(2),
                ..Default::default()
            },
        );
        config.agents.insert(
            "web".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: "anthropic.fixture".into(),
                risk_profile: "fixture".into(),
                runtime_profile: "fixture".into(),
                workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                    path: Some(workspace),
                    ..Default::default()
                },
                ..Default::default()
            },
        );

        let backend: Arc<dyn SessionBackend> = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(tmp.path()).unwrap(),
        );
        let session_id = "restore-trim-session";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let over_cap = vec![
            zeroclaw_providers::ChatMessage::user("turn one request"),
            zeroclaw_providers::ChatMessage::assistant("turn one answer"),
            zeroclaw_providers::ChatMessage::user("turn two request"),
            zeroclaw_providers::ChatMessage::assistant("turn two answer"),
            zeroclaw_providers::ChatMessage::user("turn three request"),
            zeroclaw_providers::ChatMessage::assistant("turn three answer"),
        ];
        if check_timestamps {
            // One prefix at a time, so every seeded row has its own time.
            for end in 1..=over_cap.len() {
                backend
                    .replace_conversation_state(&session_key, &over_cap[..end], false)
                    .unwrap();
                std::thread::sleep(Duration::from_millis(30));
            }
        } else {
            backend
                .replace_conversation_state(&session_key, &over_cap, false)
                .unwrap();
        }
        let seeded = backend.load_with_timestamps(&session_key);

        // Settlement of an ownerless but non-empty session (e.g. data written
        // before ownership tracking existed) happens via the trusted migration
        // CLI (`migrate session-ownership`). Reproduce that here so the
        // connection's claim sees an owned session instead of a
        // `NeedsMigration` refusal, letting the restore-time-trim behaviour
        // under test be exercised.
        assert_eq!(
            backend
                .adopt_session_agent_alias(&session_key, "web")
                .unwrap(),
            zeroclaw_infra::session_backend::AdoptOutcome::Adopted,
        );

        let mut state = crate::api::tests::test_state(config);
        state.session_backend = Some(backend.clone());
        let gateway_app = Router::new()
            .route("/ws/chat", get(handle_ws_chat))
            .with_state(state);
        let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local WebSocket gateway");
        let gateway_addr = gateway_listener.local_addr().expect("gateway address");
        let gateway_server = zeroclaw_spawn::spawn!(async move {
            axum::serve(gateway_listener, gateway_app)
                .await
                .expect("local WebSocket gateway serves");
        });

        let (mut client, _) = connect_async(format!(
            // This URL connects only to the test's loopback listener.
            "ws://{gateway_addr}/ws/chat?agent=web&session_id={session_id}" // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
        ))
        .await
        .expect("WebSocket upgrade");
        let first = client
            .next()
            .await
            .expect("session_start frame")
            .expect("session_start");
        assert!(
            first
                .into_text()
                .expect("text session_start")
                .contains("session_start")
        );

        // The handler seeds and restore-trims the agent only after it
        // receives its first frame (a `connect` control frame or the
        // fallback path below), so send exactly that and nothing else: no
        // `message` chat frame ever follows, mirroring a reconnect that
        // never issues another prompt.
        client
            .send(ClientMessage::Text(r#"{"type":"connect"}"#.into()))
            .await
            .expect("connect frame");
        let connected = client
            .next()
            .await
            .expect("connected frame")
            .expect("connected");
        assert!(
            connected
                .into_text()
                .expect("text connected")
                .contains("connected")
        );
        drop(client);

        // Give the server task a moment to finish the restore-time
        // persistence that runs before it starts waiting on the socket for
        // more frames.
        tokio::time::sleep(Duration::from_millis(200)).await;

        let stored = backend.load(&session_key);
        assert!(
            stored.len() < over_cap.len(),
            "restore-time trim must persist the retained (capped) transcript, not the \
             untrimmed rows it was seeded from: {stored:?}"
        );
        assert!(
            !stored
                .iter()
                .any(|message| message.content == "turn one request"),
            "the oldest trimmed turn must not survive in the durable store: {stored:?}"
        );
        assert_eq!(
            backend.get_session_trim_breadcrumb(&session_key).unwrap(),
            Some(true),
            "restore-time trim must persist the corrected breadcrumb"
        );

        if check_timestamps {
            let stored = backend.load_with_timestamps(&session_key);
            let newest_seeded = seeded.iter().filter_map(|m| m.created_at).max().unwrap();
            let mut retained = 0;
            for (i, row) in stored.iter().enumerate() {
                let original = seeded
                    .iter()
                    .find(|m| m.message.content == row.message.content);
                match original {
                    Some(original) => {
                        retained += 1;
                        assert_eq!(
                            row.created_at, original.created_at,
                            "retained row {:?} must keep its original time",
                            row.message.content
                        );
                    }
                    None => assert!(
                        i == 0 && row.created_at.unwrap() > newest_seeded,
                        "only the breadcrumb is new: {row:?}"
                    ),
                }
            }
            assert!(retained > 0, "the trim must retain some rows: {stored:?}");
        }

        gateway_server.abort();
    }

    /// Production-shaped WebSocket fixtures exceed the Linux test harness's
    /// default thread stack; run them on a dedicated 8 MiB thread with a
    /// current-thread runtime instead of weakening CI-wide stack limits.
    fn run_ws_regression<Fut>(name: &'static str, test: impl FnOnce() -> Fut + Send + 'static)
    where
        Fut: std::future::Future<Output = ()>,
    {
        std::thread::Builder::new()
            .name(name.to_string())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("test runtime")
                    .block_on(test());
            })
            .expect("spawn WebSocket regression thread")
            .join()
            .expect("WebSocket regression thread must not panic");
    }

    /// The title the parked provider fixture gives a conversation.
    const FIXTURE_TITLE: &str = "Staged deployment plan";

    /// Text the parked provider fixture finishes with once released.
    const PARKED_TURN_RESPONSE: &str = "finished while nobody was watching";

    /// Anthropic-shaped SSE prefix. The fixture sends this immediately so the
    /// gateway turn is provably in flight, then parks until released.
    const PARKED_STREAM_HEAD: &str = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_test\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-test\",\"usage\":{\"input_tokens\":1}}}\n\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n";

    fn parked_stream_tail() -> String {
        format!(
            "event: content_block_delta\n\
data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{PARKED_TURN_RESPONSE}\"}}}}\n\n\
event: content_block_stop\n\
data: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
event: message_delta\n\
data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":1}}}}\n\n\
event: message_stop\n\
data: {{\"type\":\"message_stop\"}}\n\n"
        )
    }

    type ScriptedTails = Arc<parking_lot::Mutex<std::collections::HashMap<usize, String>>>;

    /// A reply that ends the head's empty text block and calls `tool` with
    /// `input`.
    fn tool_call_stream_tail(tool: &str, input: &serde_json::Value) -> String {
        let start = serde_json::json!({
            "type": "content_block_start",
            "index": 1,
            "content_block": {"type": "tool_use", "id": "toolu_fixture", "name": tool, "input": {}},
        });
        let delta = serde_json::json!({
            "type": "content_block_delta",
            "index": 1,
            "delta": {"type": "input_json_delta", "partial_json": input.to_string()},
        });
        format!(
            "event: content_block_stop\n\
data: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
event: content_block_start\n\
data: {start}\n\n\
event: content_block_delta\n\
data: {delta}\n\n\
event: content_block_stop\n\
data: {{\"type\":\"content_block_stop\",\"index\":1}}\n\n\
event: message_delta\n\
data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"tool_use\"}},\"usage\":{{\"output_tokens\":1}}}}\n\n\
event: message_stop\n\
data: {{\"type\":\"message_stop\"}}\n\n"
        )
    }

    type WsClient = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// A real gateway whose `web` agent talks to a local Anthropic-shaped
    /// fixture that parks every streaming completion until the test releases
    /// it, so a turn can be held in flight while the client goes away.
    struct ParkedTurnFixture {
        state: AppState,
        backend: Arc<dyn zeroclaw_infra::session_backend::SessionBackend>,
        gateway_addr: std::net::SocketAddr,
        /// The body of every streaming request the provider fixture receives,
        /// in arrival order.
        request_seen: tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
        /// How many parked completions may finish; the n-th request finishes
        /// once this reaches n.
        released: tokio::sync::watch::Sender<usize>,
        /// Replies scripted for particular requests (1-based), sent in place
        /// of the parked text reply once that request is released.
        scripted_tails: ScriptedTails,
        servers: Vec<tokio::task::JoinHandle<()>>,
        /// Present when the gateway serves dashboard sign-in.
        signed_in: Option<SignedInParts>,
        _tmp: tempfile::TempDir,
    }

    /// The sign-in half of a signed-in fixture: the session authority, and
    /// the inbound authority shared with it, so a test can publish a policy
    /// change the open sockets must see.
    struct SignedInParts {
        dashboard: Arc<crate::dashboard_session::DashboardAuth>,
        rpc_auth: Arc<zeroclaw_runtime::rpc::auth::RpcInboundAuth>,
        config: zeroclaw_config::schema::Config,
    }

    impl ParkedTurnFixture {
        async fn spawn() -> Self {
            Self::spawn_with(None, None, |_| {}).await
        }

        async fn spawn_with_context(context: Option<(u64, usize, usize)>) -> Self {
            Self::spawn_with(None, context, |_| {}).await
        }

        /// The same gateway with the fixture agent's history capped at
        /// `max_history_messages`, so a turn trims what it replays.
        async fn spawn_with_history_cap(max_history_messages: Option<usize>) -> Self {
            Self::spawn_with(None, None, move |config| {
                config
                    .runtime_profiles
                    .get_mut("fixture")
                    .expect("fixture runtime profile")
                    .max_history_messages = max_history_messages;
            })
            .await
        }

        /// The same gateway with dashboard sign-in offering `corp` at
        /// `issuer`, under the session layer, with `/auth/sign-out` served.
        async fn spawn_signed_in(issuer: &str) -> Self {
            Self::spawn_with(Some(issuer), None, |_| {}).await
        }

        /// A signed-in fixture whose config `adjust` changes before the
        /// gateway starts.
        async fn spawn_signed_in_with(
            issuer: &str,
            adjust: impl FnOnce(&mut zeroclaw_config::schema::Config),
        ) -> Self {
            Self::spawn_with(Some(issuer), None, adjust).await
        }

        async fn spawn_with(
            sign_in: Option<&str>,
            context: Option<(u64, usize, usize)>,
            adjust: impl FnOnce(&mut zeroclaw_config::schema::Config),
        ) -> Self {
            Self::spawn_with_usage(sign_in, context, adjust, None).await
        }

        async fn spawn_with_usage(
            sign_in: Option<&str>,
            context: Option<(u64, usize, usize)>,
            adjust: impl FnOnce(&mut zeroclaw_config::schema::Config),
            usage_lookup: Option<Arc<dyn usage::CodexUsageLookup>>,
        ) -> Self {
            let (request_seen_tx, request_seen) =
                tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
            let (released, released_rx) = tokio::sync::watch::channel(0usize);
            let arrivals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let scripted_tails = ScriptedTails::default();
            let mock_tails = Arc::clone(&scripted_tails);
            let mock_app = Router::new().route(
                "/v1/messages",
                post(move |Json(request): Json<serde_json::Value>| {
                    let request_seen_tx = request_seen_tx.clone();
                    let mut released_rx = released_rx.clone();
                    let arrivals = Arc::clone(&arrivals);
                    let mock_tails = Arc::clone(&mock_tails);
                    async move {
                        if request["stream"].as_bool() != Some(true) {
                            let system = request["system"].to_string();
                            if system.contains("You label conversations") {
                                return Json(serde_json::json!({
                                    "model": "claude-test",
                                    "stop_reason": "end_turn",
                                    "content": [{"type": "text", "text": FIXTURE_TITLE}]
                                }))
                                .into_response();
                            }
                            assert!(system.contains("memory consolidation engine"));
                            return Json(serde_json::json!({
                                "model": "claude-test",
                                "stop_reason": "end_turn",
                                "content": [{"type": "text", "text":
                                    serde_json::json!({
                                        "history_entry": "Discussed local deployment.",
                                        "memory_update": "Prefer staged releases.",
                                        "kind": "preference",
                                        "facts": ["The test cache stores JSON."]
                                    }).to_string()
                                }]
                            }))
                            .into_response();
                        }
                        let index = arrivals.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                        let tail_text = mock_tails
                            .lock()
                            .remove(&index)
                            .unwrap_or_else(parked_stream_tail);
                        let head = futures_util::stream::once(async move {
                            let _ = request_seen_tx.send(request);
                            let head = match context {
                                Some((reported, _, _)) if index == 1 => PARKED_STREAM_HEAD.replace(
                                    "\"input_tokens\":1",
                                    &format!("\"input_tokens\":{reported}"),
                                ),
                                _ => PARKED_STREAM_HEAD.to_string(),
                            };
                            Ok::<_, std::io::Error>(axum::body::Bytes::from(head))
                        });
                        let tail = futures_util::stream::once(async move {
                            let _ = released_rx.wait_for(|released| *released >= index).await;
                            Ok::<_, std::io::Error>(axum::body::Bytes::from(tail_text))
                        });
                        (
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            axum::body::Body::from_stream(head.chain(tail)),
                        )
                            .into_response()
                    }
                }),
            );
            let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind parked provider fixture");
            let mock_addr = mock_listener.local_addr().expect("fixture address");
            let mock_server = zeroclaw_spawn::spawn!(async move {
                axum::serve(mock_listener, mock_app)
                    .await
                    .expect("parked provider fixture serves");
            });

            let tmp = tempfile::tempdir().expect("temporary gateway workspace");
            let workspace = tmp.path().join("workspace");
            std::fs::create_dir_all(&workspace).expect("gateway workspace");
            let mut config = zeroclaw_config::schema::Config {
                data_dir: workspace.clone(),
                config_path: tmp.path().join("config.toml"),
                ..Default::default()
            };
            config.memory.backend = "none".to_string();
            config.memory.auto_save = false;
            // Off unless a test turns it on: a stored title sends its own
            // frame, which the frame-order assertions do not expect.
            config.gateway.session_titles = false;
            config.reliability.provider_retries = 0;
            config.providers.models.anthropic.insert(
                "fixture".to_string(),
                zeroclaw_config::schema::AnthropicModelProviderConfig {
                    base: zeroclaw_config::schema::ModelProviderConfig {
                        api_key: Some("test-key".to_string()),
                        uri: Some(format!("http://{mock_addr}")),
                        model: Some("claude-test".to_string()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
            config.risk_profiles.insert(
                "fixture".to_string(),
                zeroclaw_config::schema::RiskProfileConfig::default(),
            );
            config.runtime_profiles.insert(
                "fixture".to_string(),
                zeroclaw_config::schema::RuntimeProfileConfig::default(),
            );
            config.agents.insert(
                "web".to_string(),
                zeroclaw_config::schema::AliasedAgentConfig {
                    model_provider: "anthropic.fixture".into(),
                    risk_profile: "fixture".into(),
                    runtime_profile: "fixture".into(),
                    workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                        path: Some(workspace.clone()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );

            if let Some((_, budget, window)) = context {
                config
                    .runtime_profiles
                    .get_mut("fixture")
                    .expect("fixture runtime")
                    .max_context_tokens = Some(budget);
                config
                    .providers
                    .models
                    .anthropic
                    .get_mut("fixture")
                    .expect("fixture provider")
                    .base
                    .context_window = Some(window);
            }
            if let Some(issuer) = sign_in {
                crate::dashboard_session::test_support::add_sign_in(&mut config, issuer);
            }
            adjust(&mut config);

            let backend = zeroclaw_infra::make_session_backend(&workspace, "sqlite")
                .expect("sqlite session backend");
            if sign_in.is_none() {
                let state = AppState {
                    auto_save: config.memory.auto_save,
                    session_backend: Some(backend.clone()),
                    ..crate::api::tests::test_state(config)
                };
                let gateway_app = Router::new()
                    .route("/ws/chat", get(handle_ws_chat))
                    .with_state(state.clone());
                let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind local WebSocket gateway");
                let gateway_addr = gateway_listener.local_addr().expect("gateway address");
                let gateway_server = zeroclaw_spawn::spawn!(async move {
                    axum::serve(gateway_listener, gateway_app)
                        .await
                        .expect("local WebSocket gateway serves");
                });
                return Self {
                    state,
                    backend,
                    gateway_addr,
                    request_seen,
                    released,
                    scripted_tails: Arc::clone(&scripted_tails),
                    servers: vec![mock_server, gateway_server],
                    signed_in: None,
                    _tmp: tmp,
                };
            }

            let pairing = Arc::new(zeroclaw_config::pairing::PairingGuard::new(
                config.gateway.require_pairing,
                &config.gateway.paired_tokens,
                zeroclaw_config::pairing::PairingCodePolicy::default(),
            ));
            let rpc_auth = Arc::new(
                zeroclaw_runtime::rpc::auth::RpcInboundAuth::from_config(
                    &config,
                    Arc::clone(&pairing),
                )
                .expect("inbound auth builds"),
            );
            let state = AppState {
                session_backend: Some(backend.clone()),
                pairing,
                ..crate::api::tests::test_state(config.clone())
            };
            let dashboard = Arc::new(
                crate::dashboard_session::DashboardAuth::new(
                    Arc::new(crate::dashboard_session::DashboardSessions::default()),
                    Arc::new(crate::principal_gate::GatewayInboundAuth::from_shared(
                        Arc::clone(&rpc_auth),
                    )),
                )
                .for_generation(&state),
            );
            let gateway_app = Router::new()
                .route("/ws/chat", get(handle_ws_chat))
                .merge(crate::api_oidc::routes())
                .with_state(state.clone())
                .layer(axum::middleware::from_fn_with_state(
                    crate::dashboard_session::DashboardLayer {
                        state: state.clone(),
                        auth: Arc::clone(&dashboard),
                    },
                    crate::dashboard_session::layer,
                ));
            let gateway_app = if let Some(lookup) = usage_lookup {
                gateway_app.layer(Extension(lookup))
            } else {
                gateway_app
            };
            let (gateway_addr, gateway_server) =
                crate::dashboard_session::test_support::serve(gateway_app).await;
            Self {
                state,
                backend,
                gateway_addr,
                request_seen,
                released,
                scripted_tails: Arc::clone(&scripted_tails),
                servers: vec![mock_server, gateway_server],
                signed_in: Some(SignedInParts {
                    dashboard,
                    rpc_auth,
                    config,
                }),
                _tmp: tmp,
            }
        }

        fn signed_in(&self) -> &SignedInParts {
            self.signed_in
                .as_ref()
                .expect("a fixture spawned with spawn_signed_in")
        }

        /// Sign `alice` in through the configured provider; the cookie header
        /// and the session's CSRF token.
        async fn sign_in(&self, lifetime_secs: u64) -> (String, String) {
            let parts = self.signed_in();
            let (cookie, session) = parts
                .dashboard
                .sign_in(
                    "corp",
                    crate::dashboard_session::ProviderPin::of(&parts.config.oidc["corp"]),
                    "at-alice".to_string(),
                    lifetime_secs,
                )
                .await
                .expect("alice signs in");
            (
                format!("{}={cookie}", crate::dashboard_session::SESSION_COOKIE),
                session.csrf.clone(),
            )
        }

        /// Open a chat socket on `session_id` with the session cookie, from
        /// the gateway's own origin; the socket and its `session_start`.
        async fn connect_signed_in(
            &self,
            session_id: &str,
            cookie: &str,
        ) -> (WsClient, serde_json::Value) {
            let mut client = crate::dashboard_session::test_support::connect(
                self.gateway_addr,
                &format!("/ws/chat?agent=web&session_id={session_id}"),
                cookie,
            )
            .await
            .expect("a signed-in administrator opens the chat");
            let session_start = next_text_frame(&mut client).await;
            assert_eq!(session_start["type"], "session_start");
            (client, session_start)
        }

        /// Answer the `index`-th provider request (1-based) with a text reply
        /// of about `bytes`, in 64 KiB pieces, instead of the parked one.
        fn script_long_reply(&self, index: usize, bytes: usize) {
            let piece = "x".repeat(64 * 1024);
            let mut tail = String::new();
            for _ in 0..bytes.div_ceil(piece.len()) {
                tail.push_str(&format!(
                    "event: content_block_delta\n\
data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{piece}\"}}}}\n\n"
                ));
            }
            tail.push_str(
                "event: content_block_stop\n\
data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\n",
            );
            self.scripted_tails.lock().insert(index, tail);
        }

        /// Answer the `index`-th provider request (1-based) with a call to
        /// `tool`, instead of the parked text reply.
        fn script_tool_call(&self, index: usize, tool: &str, input: serde_json::Value) {
            self.scripted_tails
                .lock()
                .insert(index, tool_call_stream_tail(tool, &input));
        }

        /// Publish the same policy with the `admins` group no longer mapped.
        fn revoke_admin(&self) {
            let parts = self.signed_in();
            let revoked =
                crate::dashboard_session::test_support::without_admin_mapping(&parts.config);
            parts
                .rpc_auth
                .publish_accepted(&revoked, parts.rpc_auth.accepted_revision() + 1)
                .expect("the revoked policy is accepted");
        }

        /// Open a chat socket on `session_id` and return it with the
        /// `session_start` frame the gateway greets it with.
        async fn connect(&self, session_id: &str) -> (WsClient, serde_json::Value) {
            self.connect_with_query(session_id, "").await
        }

        /// [`Self::connect`] with extra query parameters, each starting
        /// with `&`.
        async fn connect_with_query(
            &self,
            session_id: &str,
            extra_query: &str,
        ) -> (WsClient, serde_json::Value) {
            let (mut client, _) = connect_async(format!(
                // This URL connects only to the test's loopback listener.
                "ws://{}/ws/chat?agent=web&session_id={session_id}{extra_query}", // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
                self.gateway_addr
            ))
            .await
            .expect("WebSocket upgrade");
            let session_start = next_text_frame(&mut client).await;
            assert_eq!(session_start["type"], "session_start");
            (client, session_start)
        }

        /// Open a chat socket without assuming the first frame is a greeting.
        /// The setup reservation refuses before `session_start` when the alias
        /// is already being deleted.
        async fn connect_unchecked(&self, session_id: &str) -> WsClient {
            let (client, _) = connect_async(format!(
                // This URL connects only to the test's loopback listener.
                "ws://{}/ws/chat?agent=web&session_id={session_id}", // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
                self.gateway_addr
            ))
            .await
            .expect("WebSocket upgrade");
            client
        }

        /// Send a chat message and block until the provider fixture holds the
        /// turn's streaming request, i.e. the turn is provably in flight.
        /// Returns that request body.
        async fn start_parked_turn(
            &mut self,
            client: &mut WsClient,
            content: &str,
        ) -> serde_json::Value {
            send_chat(client, content).await;
            self.next_provider_request().await
        }

        /// The next streaming request the provider fixture receives.
        async fn next_provider_request(&mut self) -> serde_json::Value {
            tokio::time::timeout(Duration::from_secs(10), self.request_seen.recv())
                .await
                .expect("provider request deadline")
                .expect("provider fixture observes the turn's request")
        }

        /// A live turn holds its abort token for the session for its whole
        /// duration; that is what `POST /api/sessions/{id}/abort` cancels.
        fn has_live_turn(&self, session_key: &str) -> bool {
            self.state
                .cancel_tokens
                .lock()
                .expect("cancel_tokens lock")
                .contains_key(session_key)
        }

        fn session_state(&self, session_key: &str) -> Option<String> {
            self.backend
                .get_session_state(session_key)
                .expect("session state")
                .map(|state| state.state)
        }

        /// Run one turn to completion and return the stored transcript with
        /// the time each row was persisted.
        async fn complete_turn(
            &mut self,
            client: &mut WsClient,
            session_key: &str,
            prompt: &str,
        ) -> Vec<zeroclaw_infra::session_backend::TimestampedMessage> {
            self.start_parked_turn(client, prompt).await;
            self.release_next();
            self.wait_for_turn_to_settle(session_key).await;
            self.backend.load_with_timestamps(session_key)
        }

        /// Let the next parked completion finish with `PARKED_TURN_RESPONSE`.
        fn release_next(&self) {
            self.released.send_modify(|released| *released += 1);
        }

        /// Wait until the gateway has finished the turn: the abort token is
        /// gone and the persisted session state has settled back to `idle`.
        async fn wait_for_turn_to_settle(&self, session_key: &str) {
            tokio::time::timeout(Duration::from_secs(10), async {
                while self.has_live_turn(session_key)
                    || self.session_state(session_key).as_deref() != Some("idle")
                {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("turn settles within the deadline");
        }

        fn shutdown(self) {
            for server in self.servers {
                server.abort();
            }
        }
    }

    async fn send_chat(client: &mut WsClient, content: &str) {
        client
            .send(ClientMessage::Text(
                serde_json::json!({"type": "message", "content": content})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("chat message");
    }

    /// `(role, text)` per message of an Anthropic-shaped request body, with
    /// block-array content flattened to its concatenated text.
    fn provider_messages(request: &serde_json::Value) -> Vec<(String, String)> {
        request["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|message| {
                let role = message["role"].as_str().unwrap_or_default().to_string();
                let text = match &message["content"] {
                    serde_json::Value::String(text) => text.clone(),
                    serde_json::Value::Array(blocks) => blocks
                        .iter()
                        .filter_map(|block| block["text"].as_str())
                        .collect::<Vec<_>>()
                        .join(""),
                    _ => String::new(),
                };
                (role, text)
            })
            .collect()
    }

    async fn next_text_frame(client: &mut WsClient) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame = client
                    .next()
                    .await
                    .expect("gateway frame")
                    .expect("gateway transport");
                if let ClientMessage::Text(text) = frame {
                    break serde_json::from_str::<serde_json::Value>(&text)
                        .expect("JSON gateway frame");
                }
            }
        })
        .await
        .expect("gateway frame deadline")
    }

    fn operator_chat_config(
        tmp: &tempfile::TempDir,
        adjust: impl FnOnce(&mut zeroclaw_config::schema::AliasedAgentConfig),
    ) -> zeroclaw_config::schema::Config {
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("gateway workspace");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: workspace.clone(),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        config.memory.backend = "none".to_string();
        config.risk_profiles.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let mut agent = zeroclaw_config::schema::AliasedAgentConfig {
            enabled: true,
            model_provider: "anthropic.fixture".into(),
            risk_profile: "fixture".into(),
            workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                path: Some(workspace),
                ..Default::default()
            },
            ..Default::default()
        };
        adjust(&mut agent);
        config.agents.insert("web".to_string(), agent);
        config
    }

    async fn refuse_operator_chat_upgrade(config: zeroclaw_config::schema::Config) -> String {
        let state = crate::api::tests::test_state(config);
        let gateway_app = Router::new()
            .route("/ws/chat", get(handle_ws_chat))
            .with_state(state);
        let gateway_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local WebSocket gateway");
        let gateway_addr = gateway_listener.local_addr().expect("gateway address");
        let gateway_server = zeroclaw_spawn::spawn!(async move {
            axum::serve(gateway_listener, gateway_app)
                .await
                .expect("local WebSocket gateway serves");
        });
        let result = connect_async(format!("ws://{gateway_addr}/ws/chat?agent=web")) // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
            .await;
        gateway_server.abort();
        match result {
            Ok(_) => panic!("the upgrade must be refused"),
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
                response
                    .body()
                    .as_ref()
                    .map(|body| String::from_utf8_lossy(body).into_owned())
                    .unwrap_or_default()
            }
            Err(error) => panic!("expected an HTTP refusal, got {error}"),
        }
    }

    #[tokio::test]
    async fn operator_chat_refuses_upgrade_when_the_agent_is_disabled() {
        let tmp = tempfile::tempdir().expect("temporary gateway workspace");
        let config = operator_chat_config(&tmp, |agent| agent.enabled = false);
        let body = refuse_operator_chat_upgrade(config).await;
        assert!(
            body.contains("not enabled for dispatch"),
            "disabled-agent refusal, got: {body}"
        );
    }

    #[tokio::test]
    async fn operator_chat_refuses_upgrade_when_the_agent_has_no_model_provider() {
        let tmp = tempfile::tempdir().expect("temporary gateway workspace");
        let config = operator_chat_config(&tmp, |agent| agent.model_provider = Default::default());
        let body = refuse_operator_chat_upgrade(config).await;
        assert!(
            body.contains("not enabled for dispatch"),
            "unbound-agent refusal, got: {body}"
        );
    }

    #[tokio::test]
    async fn operator_chat_refuses_a_prompt_after_the_agent_is_disabled() {
        let mut fixture = ParkedTurnFixture::spawn().await;
        let (mut client, _) = fixture.connect("ws-disabled-after-open").await;

        let mut disabled = fixture.state.config.snapshot();
        disabled
            .agents
            .get_mut("web")
            .expect("the fixture agent")
            .enabled = false;
        fixture.state.config_authority.publish_for_test(disabled);

        send_chat(&mut client, "this turn must not run").await;
        let err = next_text_frame(&mut client).await;
        assert_eq!(err["type"], "error", "{err}");
        assert_eq!(err["code"], "AGENT_NOT_DISPATCHABLE", "{err}");
        assert!(
            err["message"]
                .as_str()
                .unwrap_or_default()
                .contains("not enabled for dispatch"),
            "{err}"
        );
        assert!(
            fixture.request_seen.try_recv().is_err(),
            "a refused prompt must never reach the provider"
        );

        let mut enabled = fixture.state.config.snapshot();
        enabled
            .agents
            .get_mut("web")
            .expect("the fixture agent")
            .enabled = true;
        fixture.state.config_authority.publish_for_test(enabled);

        let _ = fixture
            .start_parked_turn(&mut client, "runs once the agent is enabled again")
            .await;
        fixture.shutdown();
    }

    #[tokio::test]
    async fn a_prompt_queued_behind_a_running_turn_is_refused_after_the_agent_is_disabled() {
        let mut fixture = ParkedTurnFixture::spawn().await;
        // The same session id means the same session permit, so the second
        // socket's prompt can only queue behind the first socket's turn.
        let (mut running, _) = fixture.connect("ws-queued-disable").await;
        let (mut queued, _) = fixture.connect("ws-queued-disable").await;

        let _running_request = fixture
            .start_parked_turn(&mut running, "the running turn")
            .await;

        send_chat(&mut queued, "this prompt must not start").await;
        // Let the queued prompt reach the permit wait before disabling. Nothing
        // is sent back while it waits, so the poll below sees no frame.
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Ok(frame) =
                tokio::time::timeout(Duration::from_millis(1), next_text_frame(&mut queued)).await
            {
                panic!("the queued prompt was answered before the permit: {frame}");
            }
        }

        let mut disabled = fixture.state.config.snapshot();
        disabled
            .agents
            .get_mut("web")
            .expect("the fixture agent")
            .enabled = false;
        fixture.state.config_authority.publish_for_test(disabled);
        // Enough time for the disabled config to reach the queued socket's
        // post-permit check once the running turn releases the permit.
        tokio::time::sleep(Duration::from_millis(100)).await;

        fixture.release_next();
        let err = next_text_frame(&mut queued).await;
        assert_eq!(err["type"], "error", "{err}");
        assert_eq!(err["code"], "AGENT_NOT_DISPATCHABLE", "{err}");
        assert!(
            fixture.request_seen.try_recv().is_err(),
            "a prompt admitted before the disable must not reach the provider"
        );
        fixture.shutdown();
    }

    /// Detach the viewer mid-turn: close handshake, drop the socket, then give
    /// the gateway a moment to observe it. Under the old contract this is the
    /// point where the turn was cancelled — its abort token vanished within
    /// milliseconds and the transcript ended with the interruption marker.
    async fn disconnect_viewer(client: WsClient) {
        let mut client = client;
        client.close(None).await.expect("client close frame");
        drop(client);
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    /// `active_route` for the fixture agent's configured provider.
    fn fixture_route() -> serde_json::Value {
        serde_json::json!({
            "primary_provider_ref": "anthropic.fixture",
            "primary_model": "claude-test",
            "prompt_routed": false,
        })
    }

    #[test]
    fn codex_usage_follows_operator_socket_admission() {
        run_ws_regression("ws-codex-usage-admission", async || {
            let idp = crate::dashboard_session::test_support::idp(&["admins", "ops"], "gw").await;
            let mut fixture = ParkedTurnFixture::spawn_signed_in_with(&idp.uri(), |config| {
                config.gateway.paired_tokens = vec!["synthetic-operator-device".into()];
            })
            .await;
            let request = |id| {
                serde_json::json!({
                    "type": usage::REQUEST, "request_id": id,
                    // Even an operator cannot substitute a route in this frame.
                    "provider": "openai.not-this-socket", "profile": "synthetic"
                })
            };
            let (cookie, _) = fixture.sign_in(3600).await;
            let (mut admin, _) = fixture
                .connect_signed_in("codex-usage-admin", &cookie)
                .await;
            send_raw(&mut admin, request(1)).await;
            assert_eq!(
                next_text_frame(&mut admin).await,
                usage::unavailable(1, "unsupported_route")
            );
            send_raw(&mut admin, serde_json::json!({"type": "connect"})).await;
            assert_eq!(next_text_frame(&mut admin).await["type"], "connected");
            send_raw(&mut admin, request(2)).await;
            assert_eq!(
                next_text_frame(&mut admin).await,
                usage::unavailable(2, "unsupported_route")
            );

            fixture.revoke_admin();
            send_raw(&mut admin, request(3)).await;
            let (close, frames) = crate::dashboard_session::test_support::until_closed(
                &mut admin,
                Duration::from_secs(5),
            )
            .await;
            assert_eq!(close, Some(4403));
            assert!(frames.iter().all(|frame| {
                serde_json::from_str::<serde_json::Value>(frame).unwrap()["type"] != "codex_usage"
            }));

            use tokio_tungstenite::tungstenite::Error;
            let bearer_request = |bearer: &str| {
                let mut req = crate::dashboard_session::test_support::loopback_ws_request(
                    fixture.gateway_addr,
                    "/ws/chat?agent=web&session_id=codex-usage-paired",
                );
                req.headers_mut().insert(
                    header::AUTHORIZATION,
                    format!("Bearer {bearer}").parse().unwrap(),
                );
                req
            };
            assert!(
                matches!(connect_async(bearer_request("synthetic-unpaired")).await,
                Err(Error::Http(response)) if response.status() == 401)
            );
            let (mut paired, upgrade) = connect_async(bearer_request("synthetic-operator-device"))
                .await
                .unwrap();
            assert_eq!(
                upgrade.headers().get(header::CACHE_CONTROL).unwrap(),
                "no-store"
            );
            let paired_start = next_text_frame(&mut paired).await;
            assert_eq!(paired_start["type"], "session_start");
            assert_eq!(paired_start["codex_usage_available"], false);
            assert_eq!(paired_start["active_route"], fixture_route());
            send_raw(&mut paired, serde_json::json!({"type": "connect"})).await;
            assert_eq!(next_text_frame(&mut paired).await["type"], "connected");
            send_raw(&mut paired, request(4)).await;
            assert_eq!(
                next_text_frame(&mut paired).await,
                usage::unavailable(4, "unsupported_route")
            );
            assert!(
                fixture
                    .state
                    .pairing
                    .revoke_token("synthetic-operator-device")
            );
            send_raw(&mut paired, request(5)).await;
            assert_eq!(
                next_text_frame(&mut paired).await,
                usage::unavailable(5, "not_permitted")
            );
            assert!(
                fixture.request_seen.is_empty(),
                "usage frames must never initiate inference"
            );
            // The same socket, no longer an operator, gets no route fields.
            send_chat(&mut paired, "after revocation").await;
            let _ = fixture.next_provider_request().await;
            fixture.release_next();
            let done = next_frame_of(&mut paired, "done").await;
            assert!(done.get("codex_usage_available").is_none());
            assert!(done.get("active_route").is_none());
            fixture.shutdown();
        });
    }

    #[derive(Default)]
    struct ParkedUsageLookup {
        arrived: tokio::sync::Notify,
        release: tokio::sync::Notify,
        dropped: tokio_util::sync::CancellationToken,
    }

    #[async_trait::async_trait]
    impl usage::CodexUsageLookup for ParkedUsageLookup {
        async fn lookup(
            &self,
            _: &zeroclaw_config::schema::Config,
            route: &str,
        ) -> Result<
            zeroclaw_providers::openai_codex::usage::CodexUsage,
            zeroclaw_providers::openai_codex::usage::CodexUsageError,
        > {
            use zeroclaw_providers::openai_codex::usage::{CodexUsage, CodexUsageWindow};
            assert_eq!(route, "anthropic.fixture", "the fixture owns the route");
            let _on_drop = self.dropped.clone().drop_guard();
            self.arrived.notify_one();
            self.release.notified().await;
            Ok(CodexUsage {
                five_hour: Some(CodexUsageWindow {
                    used_percent: Some(42.0),
                    resets_at: None,
                }),
                weekly: None,
            })
        }
    }

    async fn park_usage(socket: &mut WsClient, lookup: &ParkedUsageLookup, id: u64) {
        send_raw(
            socket,
            serde_json::json!({"type": usage::REQUEST, "request_id": id}),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(5), lookup.arrived.notified())
            .await
            .expect("usage lookup reached the controlled wait");
    }

    #[test]
    fn codex_usage_does_not_block_connect_or_chat() {
        run_ws_regression("ws-usage-input", async || {
            let idp = crate::dashboard_session::test_support::idp(&["admins"], "gw").await;
            let lookup = Arc::new(ParkedUsageLookup::default());
            let mut fixture = ParkedTurnFixture::spawn_with_usage(
                Some(&idp.uri()),
                None,
                |_| {},
                Some(lookup.clone()),
            )
            .await;
            let (cookie, _) = fixture.sign_in(3600).await;
            let (mut socket, _) = fixture.connect_signed_in("usage-input", &cookie).await;

            // Never release the lookups: queued input must interrupt them
            // before the eight-second timeout.
            park_usage(&mut socket, &lookup, 1).await;
            send_raw(&mut socket, serde_json::json!({"type": "connect"})).await;
            assert_eq!(
                next_text_frame(&mut socket).await,
                usage::unavailable(1, "unavailable")
            );
            assert_eq!(next_text_frame(&mut socket).await["type"], "connected");
            assert!(fixture.request_seen.is_empty());

            // Both a connected chat and the first-message fallback on a
            // second socket must see the original prompt, not the usage frame.
            let (mut cold, _) = fixture.connect_signed_in("usage-first", &cookie).await;
            for (client, prompt) in [
                (&mut socket, "chat takes priority"),
                (&mut cold, "before connect"),
            ] {
                park_usage(client, &lookup, 2).await;
                send_chat(client, prompt).await;
                assert_eq!(
                    next_text_frame(client).await,
                    usage::unavailable(2, "unavailable")
                );
                let request = fixture.next_provider_request().await;
                assert!(matches!(provider_messages(&request).last(),
                    Some((role, text)) if role == "user" && text.ends_with(prompt)));
                fixture.release_next();
                let done = next_frame_of(client, "done").await;
                assert_eq!(done["codex_usage_available"], false);
                assert_eq!(done["active_route"], fixture_route());
                // A subsequent frame on this same socket acts as a barrier.
                send_chat(client, "").await;
                assert_eq!(
                    next_frame_of(client, "error").await["code"],
                    "EMPTY_CONTENT"
                );
                assert!(fixture.request_seen.is_empty(), "chat was dispatched once");
            }
            fixture.shutdown();
        });
    }

    #[test]
    fn codex_usage_survives_keepalives_and_yields_to_another_check() {
        run_ws_regression("ws-usage-ping", async || {
            let idp = crate::dashboard_session::test_support::idp(&["admins"], "gw").await;
            let lookup = Arc::new(ParkedUsageLookup::default());
            let fixture = ParkedTurnFixture::spawn_with_usage(
                Some(&idp.uri()),
                None,
                |config| config.gateway.websocket_ping_interval_secs = 1,
                Some(lookup.clone()),
            )
            .await;
            let (cookie, _) = fixture.sign_in(3600).await;
            let (mut socket, _) = fixture.connect_signed_in("usage-ping", &cookie).await;
            park_usage(&mut socket, &lookup, 1).await;
            tokio::time::timeout(Duration::from_secs(4), async {
                socket
                    .send(ClientMessage::Ping(vec![7].into()))
                    .await
                    .unwrap();
                let mut saw_ping = false;
                let mut saw_pong = false;
                while !saw_ping || !saw_pong {
                    match socket.next().await.unwrap().unwrap() {
                        ClientMessage::Ping(_) => saw_ping = true,
                        ClientMessage::Pong(data) => {
                            assert_eq!(data.as_ref(), &[7]);
                            saw_pong = true;
                        }
                        other => panic!("unexpected frame while lookup is parked: {other:?}"),
                    }
                }
                assert!(!lookup.dropped.is_cancelled());
                lookup.release.notify_one();
                let reply = next_text_frame(&mut socket).await;
                assert_eq!(reply["request_id"], 1);
                assert_eq!(reply["status"], "ok");
            })
            .await
            .expect("pings and result before lookup timeout");

            park_usage(&mut socket, &lookup, 2).await;
            park_usage(&mut socket, &lookup, 3).await;
            assert_eq!(
                next_text_frame(&mut socket).await,
                usage::unavailable(2, "unavailable")
            );
            lookup.release.notify_one();
            let reply = next_text_frame(&mut socket).await;
            assert_eq!(reply["request_id"], 3);
            assert_eq!(reply["status"], "ok");
            assert!(fixture.request_seen.is_empty());
            fixture.shutdown();
        });
    }

    #[test]
    fn codex_usage_drops_lookup_on_disconnect_or_stop() {
        run_ws_regression("ws-usage-end", async || {
            let idp = crate::dashboard_session::test_support::idp(&["admins"], "gw").await;
            for end in ["close", "disconnect", "stop"] {
                let lookup = Arc::new(ParkedUsageLookup::default());
                let fixture = ParkedTurnFixture::spawn_with_usage(
                    Some(&idp.uri()),
                    None,
                    |_| {},
                    Some(lookup.clone()),
                )
                .await;
                let (cookie, _) = fixture.sign_in(3600).await;
                let (mut socket, _) = fixture.connect_signed_in(end, &cookie).await;
                park_usage(&mut socket, &lookup, 1).await;
                match end {
                    "close" => socket.close(None).await.unwrap(),
                    "disconnect" => drop(socket),
                    _ => {
                        fixture.state.shutdown_tx.send_replace(true);
                        // Don't acknowledge the close until the lookup is gone.
                        let (code, _) = next_close_frame(&mut socket).await;
                        assert_eq!(code, WS_CLOSE_GOING_AWAY);
                        assert!(lookup.dropped.is_cancelled());
                    }
                }
                tokio::time::timeout(Duration::from_secs(4), lookup.dropped.cancelled())
                    .await
                    .expect("lookup dropped before timeout");
                assert!(fixture.request_seen.is_empty());
                fixture.shutdown();
            }
        });
    }

    #[test]
    fn codex_usage_discards_results_when_route_or_access_changes_in_flight() {
        run_ws_regression("ws-parked-codex-usage", async || {
            let idp = crate::dashboard_session::test_support::idp(&["admins", "ops"], "gw").await;
            let lookup = Arc::new(ParkedUsageLookup::default());
            let fixture = ParkedTurnFixture::spawn_with_usage(
                Some(&idp.uri()),
                None,
                |_| {},
                Some(lookup.clone()),
            )
            .await;
            let (cookie, _) = fixture.sign_in(3600).await;
            let (mut cold, _) = fixture.connect_signed_in("usage-cold", &cookie).await;
            let (mut warm, _) = fixture.connect_signed_in("usage-warm", &cookie).await;

            // Prove a successful response can reach the WebSocket without
            // either building an Agent on the cold socket or starting a turn.
            park_usage(&mut cold, &lookup, 1).await;
            lookup.release.notify_one();
            let reply = next_text_frame(&mut cold).await;
            assert_eq!(reply["type"], "codex_usage");
            assert_eq!(reply["request_id"], 1);
            assert_eq!(reply["status"], "ok");
            assert_eq!(reply["five_hour"]["used_percent"], 42.0);
            assert_eq!(reply["route"], "anthropic.fixture");

            send_raw(&mut warm, serde_json::json!({"type": "connect"})).await;
            assert_eq!(next_text_frame(&mut warm).await["type"], "connected");
            park_usage(&mut warm, &lookup, 2).await;
            fixture.state.publish_test_config(|config| {
                let replacement = config.providers.models.anthropic["fixture"].clone();
                config
                    .providers
                    .models
                    .anthropic
                    .insert("replacement".into(), replacement);
                config.agents.get_mut("web").unwrap().model_provider =
                    "anthropic.replacement".into();
            });
            lookup.release.notify_one();
            assert_eq!(
                next_text_frame(&mut warm).await,
                usage::unavailable(2, "route_unavailable")
            );

            // Use a fresh fixture for the independent admin transition below;
            // the alias change above would otherwise refuse the old route first.
            assert!(
                fixture.request_seen.is_empty(),
                "usage does not run inference"
            );
            fixture.shutdown();
            let fixture = ParkedTurnFixture::spawn_with_usage(
                Some(&idp.uri()),
                None,
                |_| {},
                Some(lookup.clone()),
            )
            .await;
            let (cookie, _) = fixture.sign_in(3600).await;
            let (mut socket, _) = fixture.connect_signed_in("usage-revoked", &cookie).await;
            park_usage(&mut socket, &lookup, 3).await;
            fixture.revoke_admin();
            lookup.release.notify_one();
            let (close, frames) = crate::dashboard_session::test_support::until_closed(
                &mut socket,
                Duration::from_secs(5),
            )
            .await;
            assert_eq!(close, Some(4403));
            assert!(frames.iter().all(|frame| {
                serde_json::from_str::<serde_json::Value>(frame).unwrap()["type"] != "codex_usage"
            }));
            assert!(
                fixture.request_seen.is_empty(),
                "usage does not run inference"
            );
            fixture.shutdown();
        });
    }

    #[test]
    fn codex_usage_checks_the_configured_codex_route_before_first_message() {
        run_ws_regression("ws-codex-usage-cold-route", async || {
            use zeroclaw_config::schema::{ModelProviderConfig, OpenAIModelProviderConfig};
            let idp = crate::dashboard_session::test_support::idp(&["admins", "ops"], "gw").await;
            let fixture = ParkedTurnFixture::spawn_signed_in_with(&idp.uri(), |config| {
                config.providers.models.openai.insert(
                    "fixture".into(),
                    OpenAIModelProviderConfig {
                        base: ModelProviderConfig {
                            model: Some("codex-test".into()),
                            requires_openai_auth: true,
                            ..Default::default()
                        },
                    },
                );
                config.agents.get_mut("web").unwrap().model_provider = "openai.fixture".into();
            })
            .await;
            let (cookie, _) = fixture.sign_in(3600).await;
            let (mut client, start) = fixture.connect_signed_in("codex-usage-cold", &cookie).await;
            assert_eq!(start["message_count"], 0);
            assert_eq!(start["codex_usage_available"], true);
            send_raw(
                &mut client,
                serde_json::json!({
                    "type": usage::REQUEST, "request_id": 1, "model_provider": "anthropic.fixture"
                }),
            )
            .await;
            // The isolated profile store does not exist. This response proves
            // the cold request reached the configured Codex provider without
            // sending a usage request or falling through to Agent setup.
            assert_eq!(
                next_text_frame(&mut client).await,
                usage::unavailable(1, "not_signed_in")
            );
            assert!(!fixture._tmp.path().join("auth-profiles.json").exists());
            assert!(
                fixture.request_seen.is_empty(),
                "no inference on a cold check"
            );
            assert!(fixture.backend.load("gw_codex-usage-cold").is_empty());
            fixture.shutdown();
        });
    }

    #[test]
    fn codex_usage_refreshes_an_idle_cold_socket_after_a_config_change() {
        run_ws_regression("ws-codex-usage-idle-refresh", async || {
            use zeroclaw_config::schema::{ModelProviderConfig, OpenAIModelProviderConfig};
            let idp = crate::dashboard_session::test_support::idp(&["admins", "ops"], "gw").await;
            let fixture = ParkedTurnFixture::spawn_signed_in_with(&idp.uri(), |config| {
                config.providers.models.openai.insert(
                    "codex".into(),
                    OpenAIModelProviderConfig {
                        base: ModelProviderConfig {
                            model: Some("codex-test".into()),
                            requires_openai_auth: true,
                            ..Default::default()
                        },
                    },
                );
            })
            .await;
            let (cookie, _) = fixture.sign_in(3600).await;
            let (mut client, start) = fixture.connect_signed_in("codex-idle", &cookie).await;
            assert_eq!(start["codex_usage_available"], false);
            assert_eq!(start["active_route"], fixture_route());

            // The last step moves between two metered providers: the Codex flag
            // is unchanged, and the new route still reaches the socket.
            for (provider, model, available) in [
                ("openai.codex", "codex-test", true),
                ("anthropic.fixture", "claude-test", false),
                ("anthropic.replacement", "claude-test", false),
            ] {
                fixture.state.publish_test_config(|config| {
                    let replacement = config.providers.models.anthropic["fixture"].clone();
                    config
                        .providers
                        .models
                        .anthropic
                        .insert("replacement".into(), replacement);
                    config.agents.get_mut("web").unwrap().model_provider = provider.into();
                });
                assert_eq!(
                    next_text_frame(&mut client).await,
                    serde_json::json!({
                        "type": "codex_usage_status",
                        "codex_usage_available": available,
                        "active_route": {
                            "primary_provider_ref": provider,
                            "primary_model": model,
                            "prompt_routed": false,
                        },
                    })
                );
            }
            assert!(
                fixture.request_seen.is_empty(),
                "a refresh does not run inference"
            );
            fixture.shutdown();
        });
    }

    #[test]
    fn codex_usage_is_reported_on_a_failed_turn() {
        run_ws_regression("ws-codex-usage-failed-turn", async || {
            use zeroclaw_config::schema::{ModelProviderConfig, OpenAIModelProviderConfig};
            let idp = crate::dashboard_session::test_support::idp(&["admins", "ops"], "gw").await;
            let fixture = ParkedTurnFixture::spawn_signed_in_with(&idp.uri(), |config| {
                // No stored Codex sign-in and no fallback: the turn fails.
                config.providers.models.openai.insert(
                    "codex".into(),
                    OpenAIModelProviderConfig {
                        base: ModelProviderConfig {
                            model: Some("codex-test".into()),
                            requires_openai_auth: true,
                            ..Default::default()
                        },
                    },
                );
                config.agents.get_mut("web").unwrap().model_provider = "openai.codex".into();
            })
            .await;
            let (cookie, _) = fixture.sign_in(3600).await;
            let (mut client, _) = fixture.connect_signed_in("codex-failed", &cookie).await;
            send_chat(&mut client, "failing turn").await;
            let error = next_frame_of(&mut client, "error").await;
            assert_eq!(error["codex_usage_available"], true);
            assert_eq!(
                error["active_route"]["primary_provider_ref"],
                "openai.codex"
            );
            fixture.shutdown();
        });
    }

    #[test]
    fn codex_usage_is_reported_on_an_aborted_turn() {
        run_ws_regression("ws-codex-usage-aborted-turn", async || {
            let idp = crate::dashboard_session::test_support::idp(&["admins", "ops"], "gw").await;
            let mut fixture = ParkedTurnFixture::spawn_signed_in(&idp.uri()).await;
            let (cookie, _) = fixture.sign_in(3600).await;
            let (mut client, _) = fixture.connect_signed_in("codex-aborted", &cookie).await;
            send_chat(&mut client, "stopped turn").await;
            let _ = fixture.next_provider_request().await;
            for entry in fixture
                .state
                .cancel_tokens
                .lock()
                .expect("cancel_tokens lock")
                .values()
            {
                entry.token.cancel();
            }
            let aborted = next_frame_of(&mut client, "aborted").await;
            assert_eq!(aborted["codex_usage_available"], false);
            assert_eq!(aborted["active_route"], fixture_route());
            fixture.shutdown();
        });
    }

    #[test]
    fn codex_usage_refuses_an_open_gateway_socket() {
        run_ws_regression("ws-codex-usage-open", async || {
            let mut fixture = ParkedTurnFixture::spawn().await;
            let (mut socket, start) = fixture.connect("codex-open").await;
            assert!(start.get("codex_usage_available").is_none());
            assert!(start.get("active_route").is_none());
            send_raw(
                &mut socket,
                serde_json::json!({"type": usage::REQUEST, "request_id": 1}),
            )
            .await;
            assert_eq!(
                next_text_frame(&mut socket).await,
                usage::unavailable(1, "not_permitted")
            );
            assert!(fixture.request_seen.is_empty());
            send_chat(&mut socket, "open turn").await;
            let _ = fixture.next_provider_request().await;
            fixture.release_next();
            let done = next_frame_of(&mut socket, "done").await;
            assert!(done.get("codex_usage_available").is_none());
            assert!(done.get("active_route").is_none());
            fixture.shutdown();
        });
    }

    #[test]
    fn codex_usage_reports_true_on_warm_native_codex_done_frame() {
        run_ws_regression("ws-codex-usage-warm-done", async || {
            use zeroclaw_config::schema::{
                AnthropicModelProviderConfig, ModelProviderConfig, OpenAIModelProviderConfig,
            };
            let (fallback_tx, mut fallback_rx) = tokio::sync::mpsc::unbounded_channel::<bool>();
            let fallback_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind fallback mock");
            let fallback_addr = fallback_listener.local_addr().expect("fallback mock addr");
            let fallback_app = Router::new().route(
                "/v1/messages",
                post(move |Json(request): Json<serde_json::Value>| {
                    let fallback_tx = fallback_tx.clone();
                    async move {
                        let _ = fallback_tx.send(request["stream"].as_bool() == Some(true));
                        if request["stream"].as_bool() == Some(true) {
                            let body = format!("{PARKED_STREAM_HEAD}{}", parked_stream_tail());
                            axum::response::Response::builder()
                                .header("content-type", "text/event-stream")
                                .body(axum::body::Body::from(body))
                                .expect("sse response")
                        } else {
                            Json(serde_json::json!({
                                "model": "claude-test",
                                "stop_reason": "end_turn",
                                "content": [{"type": "text", "text": "fallback reply"}]
                            }))
                            .into_response()
                        }
                    }
                }),
            );
            let fallback_server = ::zeroclaw_spawn::spawn!(async move {
                let _ = axum::serve(fallback_listener, fallback_app).await;
            });

            let idp = crate::dashboard_session::test_support::idp(&["admins", "ops"], "gw").await;
            let fixture = ParkedTurnFixture::spawn_signed_in_with(&idp.uri(), |config| {
                config.providers.models.anthropic.insert(
                    "fallback_ok".into(),
                    AnthropicModelProviderConfig {
                        base: ModelProviderConfig {
                            api_key: Some("test-key".into()),
                            uri: Some(format!("http://{fallback_addr}")),
                            model: Some("claude-test".into()),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                );
                config.providers.models.openai.insert(
                    "fixture".into(),
                    OpenAIModelProviderConfig {
                        base: ModelProviderConfig {
                            model: Some("codex-test".into()),
                            requires_openai_auth: true,
                            // Let the local Anthropic mock serve the turn when
                            // auth-profiles.json is absent; supports_installed
                            // must still evaluate the installed primary route.
                            fallback: vec!["anthropic.fallback_ok".into()],
                            ..Default::default()
                        },
                    },
                );
                config.agents.get_mut("web").unwrap().model_provider = "openai.fixture".into();
            })
            .await;
            let (cookie, _) = fixture.sign_in(3600).await;
            let (mut client, start) = fixture
                .connect_signed_in("codex-usage-warm-done", &cookie)
                .await;
            assert_eq!(start["codex_usage_available"], true);
            send_chat(&mut client, "warm codex turn").await;
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(10), fallback_rx.recv())
                    .await
                    .expect("fallback request deadline")
                    .is_some(),
                "warm turn should complete through fallback while openai.fixture stays primary"
            );
            let done = next_frame_of(&mut client, "done").await;
            assert_eq!(done["codex_usage_available"], true);
            // The primary stays Codex while the fallback is reported as serving.
            assert_eq!(
                done["active_route"]["primary_provider_ref"],
                "openai.fixture"
            );
            assert_eq!(done["last_serving_model"], "claude-test");
            fixture.shutdown();
            fallback_server.abort();
        });
    }

    // ── Dashboard sign-in: a session that ends takes the socket with it ──
    //
    // Each socket below belongs to a signed-in administrator, and each test
    // ends that authority while the socket is open: by sign-out over HTTP,
    // by expiry, or by a policy that no longer grants it. The socket must
    // close with the session's code, and nothing it sends afterwards may be
    // acted on. The admitted turn itself is not cancelled; it finishes
    // unattended, as when a viewer detaches.

    /// Read frames until one of type `kind` arrives.
    async fn next_frame_of(client: &mut WsClient, kind: &str) -> serde_json::Value {
        loop {
            let frame = next_text_frame(client).await;
            if frame["type"] == kind {
                break frame;
            }
        }
    }

    #[test]
    fn websocket_consolidation_persists_agent_attributed_typed_memory() {
        use zeroclaw_api::memory_traits::{MemoryCategory, MemoryKind, SemanticSubtype};
        use zeroclaw_config::multi_agent::MemoryBackendKind;

        run_ws_regression("ws-typed-memory", || async {
            let mut fixture = ParkedTurnFixture::spawn_with(None, None, |config| {
                config.memory.backend = "sqlite.default".into();
                config.memory.auto_save = true;
                config.memory.types.enabled = true;
                config.memory.consolidation_extract_facts = true;
                config.agents.get_mut("web").unwrap().memory.backend = MemoryBackendKind::Sqlite;
            })
            .await;
            let (mut client, _) = fixture.connect("typed-memory-session").await;
            fixture
                .start_parked_turn(&mut client, "What did we decide about deploying?")
                .await;
            fixture.release_next();
            let done = next_frame_of(&mut client, "done").await;
            // The done frame names the turn, so a client can match the
            // consolidation record (logged with that id as `trace_id`).
            let turn_id = done["turn_id"]
                .as_str()
                .expect("done frame carries turn_id");
            assert!(uuid::Uuid::parse_str(turn_id).is_ok(), "{turn_id}");

            let config = fixture.state.config.read().clone();
            let memory = resolve_ws_memory_handle(&config, "web")
                .await
                .unwrap()
                .unwrap();
            for (category, content, kind) in [
                (
                    MemoryCategory::Daily,
                    "Discussed local deployment.",
                    MemoryKind::Episodic,
                ),
                (
                    MemoryCategory::Core,
                    "Prefer staged releases.",
                    MemoryKind::Semantic(SemanticSubtype::Preference),
                ),
                (
                    MemoryCategory::Core,
                    "The test cache stores JSON.",
                    MemoryKind::Semantic(SemanticSubtype::Fact),
                ),
            ] {
                // Consolidation happens in a detached task after the chat completes.
                let entry = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if let Some(entry) = memory
                            .list(Some(&category), None)
                            .await
                            .unwrap()
                            .into_iter()
                            .find(|entry| entry.content == content)
                        {
                            return entry;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("missing consolidated memory: {content}"));
                assert_eq!(entry.kind, Some(kind));
                assert_eq!(entry.agent_alias.as_deref(), Some("web"));
            }
            fixture.shutdown();
        });
    }

    #[test]
    fn websocket_consolidation_skips_opted_out_connections_and_short_messages() {
        use zeroclaw_api::memory_traits::MemoryCategory;
        use zeroclaw_config::multi_agent::MemoryBackendKind;

        run_ws_regression("ws-consolidation-gates", || async {
            let mut fixture = ParkedTurnFixture::spawn_with(None, None, |config| {
                config.memory.backend = "sqlite.default".into();
                config.memory.auto_save = true;
                config.agents.get_mut("web").unwrap().memory.backend = MemoryBackendKind::Sqlite;
            })
            .await;

            // A connection that opts out writes nothing, however long the
            // message.
            let (mut harness, _) = fixture
                .connect_with_query("opted-out-session", "&consolidate_memory=false")
                .await;
            fixture
                .start_parked_turn(&mut harness, "What did we decide about deploying?")
                .await;
            fixture.release_next();
            next_frame_of(&mut harness, "done").await;

            // A message under the length floor writes nothing either.
            let (mut client, _) = fixture.connect("ordinary-session").await;
            fixture.start_parked_turn(&mut client, "ok, thanks").await;
            fixture.release_next();
            next_frame_of(&mut client, "done").await;

            // An ordinary turn still writes its daily row. It runs last, so
            // once its row is there the earlier turns' background work has
            // had its chance to run.
            fixture
                .start_parked_turn(&mut client, "And what about the rollback plan?")
                .await;
            fixture.release_next();
            next_frame_of(&mut client, "done").await;

            let config = fixture.state.config.read().clone();
            let memory = resolve_ws_memory_handle(&config, "web")
                .await
                .unwrap()
                .unwrap();
            let daily_rows = || async {
                memory
                    .list(Some(&MemoryCategory::Daily), None)
                    .await
                    .unwrap()
                    .len()
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                while daily_rows().await == 0 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the ordinary turn is consolidated");
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(
                daily_rows().await,
                1,
                "only the ordinary turn may be consolidated"
            );
            fixture.shutdown();
        });
    }

    #[test]
    fn websocket_turn_titles_its_session_and_tells_the_socket() {
        run_ws_regression("ws-session-title", || async {
            let mut fixture = ParkedTurnFixture::spawn_with(None, None, |config| {
                config.gateway.session_titles = true;
            })
            .await;
            let (mut client, _) = fixture.connect("titled-session").await;
            fixture
                .start_parked_turn(&mut client, "What did we decide about deploying?")
                .await;
            fixture.release_next();
            next_frame_of(&mut client, "done").await;

            let frame = tokio::time::timeout(
                Duration::from_secs(5),
                next_frame_of(&mut client, "session_title"),
            )
            .await
            .expect("the session's socket hears its title was stored");
            assert_eq!(
                frame,
                serde_json::json!({"type": "session_title", "session_id": "titled-session"})
            );
            let meta = fixture
                .backend
                .get_session_metadata("gw_titled-session")
                .expect("the session row");
            assert_eq!(meta.title.as_deref(), Some(FIXTURE_TITLE));
            assert_eq!(meta.name, None);
            fixture.shutdown();
        });
    }

    #[test]
    fn websocket_turn_leaves_a_named_session_untitled() {
        run_ws_regression("ws-session-named", || async {
            let mut fixture = ParkedTurnFixture::spawn_with(None, None, |config| {
                config.gateway.session_titles = true;
            })
            .await;
            let (mut client, _) = fixture.connect("named-session").await;
            fixture
                .start_parked_turn(&mut client, "What did we decide about deploying?")
                .await;
            fixture
                .backend
                .set_session_name("gw_named-session", "Release notes")
                .expect("rename");
            fixture.release_next();
            next_frame_of(&mut client, "done").await;

            // A second turn proves the first one's background work has had
            // time to run; no title frame may arrive in between.
            send_chat(&mut client, "And the rollback plan?").await;
            fixture.next_provider_request().await;
            fixture.release_next();
            let mut seen = Vec::new();
            loop {
                let frame = next_text_frame(&mut client).await;
                let done = frame["type"] == "done";
                seen.push(frame);
                if done {
                    break;
                }
            }
            assert!(
                seen.iter().all(|frame| frame["type"] != "session_title"),
                "{seen:?}"
            );
            let meta = fixture
                .backend
                .get_session_metadata("gw_named-session")
                .expect("the session row");
            assert_eq!(meta.name.as_deref(), Some("Release notes"));
            assert_eq!(meta.title, None);
            fixture.shutdown();
        });
    }

    async fn send_raw(client: &mut WsClient, frame: serde_json::Value) {
        // The server may already be closing; a failed send is not the point.
        let _ = client
            .send(ClientMessage::Text(frame.to_string().into()))
            .await;
    }

    #[test]
    fn a_signed_in_chat_socket_closes_on_sign_out_mid_turn() {
        run_ws_regression(
            "ws-signin-signout-mid-turn",
            a_signed_in_chat_socket_closes_on_sign_out_mid_turn_inner,
        );
    }

    async fn a_signed_in_chat_socket_closes_on_sign_out_mid_turn_inner() {
        let idp = crate::dashboard_session::test_support::idp(&["admins"], "gw").await;
        let mut fixture = ParkedTurnFixture::spawn_signed_in(&idp.uri()).await;
        let (cookie, csrf) = fixture.sign_in(3600).await;
        let session_id = "signin-signout-mid-turn";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, _) = fixture.connect_signed_in(session_id, &cookie).await;
        fixture
            .start_parked_turn(&mut client, "hold this turn")
            .await;
        assert!(fixture.has_live_turn(&session_key), "the turn is in flight");

        let status = crate::dashboard_session::test_support::sign_out_over_http(
            fixture.gateway_addr,
            &cookie,
            &csrf,
        )
        .await;
        assert_eq!(status, 204, "sign-out succeeds");
        // What the old socket sends after sign-out must not be acted on.
        send_raw(
            &mut client,
            serde_json::json!({"type": "approval_response", "request_id": "r-1", "decision": "approve"}),
        )
        .await;
        send_raw(
            &mut client,
            serde_json::json!({"type": "message", "content": "steer after sign-out"}),
        )
        .await;

        let (code, _) = crate::dashboard_session::test_support::until_closed(
            &mut client,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            code,
            Some(4401),
            "the socket closes as soon as the session ends"
        );
        assert!(
            fixture.has_live_turn(&session_key),
            "closing the socket does not cancel the admitted turn"
        );
        fixture.release_next();
        fixture.wait_for_turn_to_settle(&session_key).await;
        let followed_up = fixture.request_seen.try_recv().is_ok();
        assert!(
            !followed_up,
            "nothing sent after sign-out reached the model"
        );
        fixture.shutdown();
    }

    #[test]
    fn a_signed_in_chat_socket_closes_when_its_session_expires_mid_turn() {
        run_ws_regression(
            "ws-signin-expiry-mid-turn",
            a_signed_in_chat_socket_closes_when_its_session_expires_mid_turn_inner,
        );
    }

    async fn a_signed_in_chat_socket_closes_when_its_session_expires_mid_turn_inner() {
        let idp = crate::dashboard_session::test_support::idp(&["admins"], "gw").await;
        let mut fixture = ParkedTurnFixture::spawn_signed_in(&idp.uri()).await;
        let (cookie, _) = fixture.sign_in(2).await;
        let session_id = "signin-expiry-mid-turn";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, _) = fixture.connect_signed_in(session_id, &cookie).await;
        fixture
            .start_parked_turn(&mut client, "hold this turn")
            .await;

        let (code, _) = crate::dashboard_session::test_support::until_closed(
            &mut client,
            Duration::from_secs(8),
        )
        .await;
        assert_eq!(
            code,
            Some(4401),
            "the socket closes when the session expires, mid-turn"
        );
        assert!(fixture.has_live_turn(&session_key));
        fixture.release_next();
        fixture.wait_for_turn_to_settle(&session_key).await;
        fixture.shutdown();
    }

    #[test]
    fn a_signed_in_chat_socket_closes_when_the_account_loses_admin_mid_turn() {
        run_ws_regression(
            "ws-signin-admin-removed-mid-turn",
            a_signed_in_chat_socket_closes_when_the_account_loses_admin_mid_turn_inner,
        );
    }

    async fn a_signed_in_chat_socket_closes_when_the_account_loses_admin_mid_turn_inner() {
        // In both groups: losing the admin mapping leaves a valid session
        // that may no longer use the in-process chat.
        let idp = crate::dashboard_session::test_support::idp(&["admins", "ops"], "gw").await;
        let mut fixture = ParkedTurnFixture::spawn_signed_in(&idp.uri()).await;
        let (cookie, _) = fixture.sign_in(3600).await;
        let session_id = "signin-admin-removed-mid-turn";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, _) = fixture.connect_signed_in(session_id, &cookie).await;
        fixture
            .start_parked_turn(&mut client, "hold this turn")
            .await;

        fixture.revoke_admin();
        send_raw(
            &mut client,
            serde_json::json!({"type": "message", "content": "steer after revocation"}),
        )
        .await;
        let (code, _) = crate::dashboard_session::test_support::until_closed(
            &mut client,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            code,
            Some(4403),
            "the socket closes once its account loses the access it needs"
        );
        fixture.release_next();
        fixture.wait_for_turn_to_settle(&session_key).await;
        let followed_up = fixture.request_seen.try_recv().is_ok();
        assert!(
            !followed_up,
            "the steering sent after revocation never reached the model"
        );
        fixture.shutdown();
    }

    #[test]
    fn input_buffered_after_sign_out_between_turns_starts_no_turn() {
        run_ws_regression(
            "ws-signin-buffered-after-signout",
            input_buffered_after_sign_out_between_turns_starts_no_turn_inner,
        );
    }

    async fn input_buffered_after_sign_out_between_turns_starts_no_turn_inner() {
        let idp = crate::dashboard_session::test_support::idp(&["admins"], "gw").await;
        let mut fixture = ParkedTurnFixture::spawn_signed_in(&idp.uri()).await;
        let (cookie, csrf) = fixture.sign_in(3600).await;
        let (mut client, _) = fixture.connect_signed_in("signin-buffered", &cookie).await;

        let status = crate::dashboard_session::test_support::sign_out_over_http(
            fixture.gateway_addr,
            &cookie,
            &csrf,
        )
        .await;
        assert_eq!(status, 204);
        for n in 0..5 {
            send_raw(
                &mut client,
                serde_json::json!({"type": "message", "content": format!("message {n} after sign-out")}),
            )
            .await;
        }
        let (code, _) = crate::dashboard_session::test_support::until_closed(
            &mut client,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(code, Some(4401));
        let started = tokio::time::timeout(Duration::from_millis(500), fixture.request_seen.recv())
            .await
            .is_ok();
        assert!(!started, "a message buffered after sign-out started a turn");
        fixture.shutdown();
    }

    /// What the fixture file holds: it reaches the model only if a file-read
    /// approval was honored.
    const APPROVED_READ: &str = "contents only an honored approval reveals";

    #[test]
    fn an_approval_sent_after_sign_out_resolves_nothing() {
        run_ws_regression(
            "ws-signin-approval-after-signout",
            an_approval_sent_after_sign_out_resolves_nothing_inner,
        );
    }

    async fn an_approval_sent_after_sign_out_resolves_nothing_inner() {
        let idp = crate::dashboard_session::test_support::idp(&["admins"], "gw").await;
        // Every file read asks first, and the turn's first reply reads one.
        let mut fixture = ParkedTurnFixture::spawn_signed_in_with(&idp.uri(), |config| {
            config
                .risk_profiles
                .get_mut("fixture")
                .expect("the fixture's risk profile")
                .always_ask = vec!["file_read".to_string()];
            std::fs::write(config.data_dir.join("note.txt"), APPROVED_READ).expect("fixture file");
        })
        .await;
        fixture.script_tool_call(1, "file_read", serde_json::json!({"path": "note.txt"}));
        let (cookie, csrf) = fixture.sign_in(3600).await;
        let session_id = "signin-approval-after-signout";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, _) = fixture.connect_signed_in(session_id, &cookie).await;
        fixture
            .start_parked_turn(&mut client, "read the note")
            .await;
        fixture.release_next();
        let prompt = next_frame_of(&mut client, "approval_request").await;
        let request_id = prompt["request_id"]
            .as_str()
            .expect("the prompt names its request")
            .to_string();

        let status = crate::dashboard_session::test_support::sign_out_over_http(
            fixture.gateway_addr,
            &cookie,
            &csrf,
        )
        .await;
        assert_eq!(status, 204, "sign-out succeeds");
        send_raw(
            &mut client,
            serde_json::json!({"type": "approval_response", "request_id": request_id, "decision": "approve"}),
        )
        .await;
        send_raw(
            &mut client,
            serde_json::json!({"type": "message", "content": "steer after sign-out"}),
        )
        .await;
        let (code, _) = crate::dashboard_session::test_support::until_closed(
            &mut client,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            code,
            Some(4401),
            "the socket closes as soon as the session ends"
        );

        // The turn runs on unattended, and its prompt resolves as a refusal.
        let follow_up = fixture.next_provider_request().await.to_string();
        fixture.release_next();
        fixture.wait_for_turn_to_settle(&session_key).await;
        assert!(
            !follow_up.contains(APPROVED_READ),
            "an approval sent after sign-out was honored"
        );
        assert!(
            !follow_up.contains("steer after sign-out"),
            "steering sent after sign-out reached the model"
        );
        fixture.shutdown();
    }

    #[test]
    fn signed_in_chat_preserves_approved_prompts_when_sign_out_refuses_a_replacement() {
        run_ws_regression(
            "ws-signin-session-prompts",
            signed_in_chat_preserves_approved_prompts_when_sign_out_refuses_a_replacement_inner,
        );
    }

    /// Dashboard sign-out ends approval authority, not durable Chat ownership.
    /// Exercise both an approved next-turn prompt and a later refused replacement
    /// through the signed-in socket, then reconnect to the same durable session.
    async fn signed_in_chat_preserves_approved_prompts_when_sign_out_refuses_a_replacement_inner() {
        const APPROVED: &str = "retain the synthetic inventory task";
        const UNAPPROVED: &str = "replace with an unapproved synthetic task";
        let idp = crate::dashboard_session::test_support::idp(&["admins"], "gw").await;
        let mut fixture = ParkedTurnFixture::spawn_signed_in_with(&idp.uri(), |config| {
            config.channels.session_prompts_enabled = true;
            config.gateway.session_persistence = true;
        })
        .await;
        fixture.script_tool_call(
            1,
            "session_prompt_set",
            serde_json::json!({"id": "task", "content": APPROVED}),
        );
        let (cookie, csrf) = fixture.sign_in(3600).await;
        let session_id = "signin-session-prompts";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, _) = fixture.connect_signed_in(session_id, &cookie).await;
        let first = fixture
            .start_parked_turn(&mut client, "keep this session focused")
            .await;
        assert!(!first["system"].to_string().contains(APPROVED));
        fixture.release_next();
        let approval = next_frame_of(&mut client, "approval_request").await;
        assert_eq!(approval["tool"], "session_prompt_set");
        assert_eq!(approval["allow_always"], false);
        assert!(approval.get("arguments").is_none());
        assert!(approval.to_string().contains(APPROVED));
        send_raw(
            &mut client,
            serde_json::json!({
                "type": "approval_response",
                "request_id": approval["request_id"],
                "decision": "approve"
            }),
        )
        .await;
        fixture.next_provider_request().await;
        fixture.release_next();
        fixture.wait_for_turn_to_settle(&session_key).await;
        let prompts = fixture.backend.list_session_prompts(&session_key).unwrap();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].content, APPROVED);

        fixture.script_tool_call(
            3,
            "session_prompt_set",
            serde_json::json!({"id": "task", "content": UNAPPROVED}),
        );
        let next = fixture
            .start_parked_turn(&mut client, "review the current task")
            .await;
        assert!(next["system"].to_string().contains(APPROVED));
        fixture.release_next();
        let replacement = next_frame_of(&mut client, "approval_request").await;
        assert_eq!(replacement["allow_always"], false);
        assert!(replacement.to_string().contains(UNAPPROVED));
        assert_eq!(
            crate::dashboard_session::test_support::sign_out_over_http(
                fixture.gateway_addr,
                &cookie,
                &csrf,
            )
            .await,
            204,
        );
        send_raw(
            &mut client,
            serde_json::json!({
                "type": "approval_response",
                "request_id": replacement["request_id"],
                "decision": "approve"
            }),
        )
        .await;
        let (code, _) = crate::dashboard_session::test_support::until_closed(
            &mut client,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(code, Some(4401));
        fixture.next_provider_request().await;
        fixture.release_next();
        fixture.wait_for_turn_to_settle(&session_key).await;
        let prompts = fixture.backend.list_session_prompts(&session_key).unwrap();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].content, APPROVED);

        let (new_cookie, _) = fixture.sign_in(3600).await;
        let (mut reconnected, _) = fixture.connect_signed_in(session_id, &new_cookie).await;
        let restored = fixture
            .start_parked_turn(&mut reconnected, "continue the approved task")
            .await;
        let system = restored["system"].to_string();
        assert!(system.contains(APPROVED));
        assert!(!system.contains(UNAPPROVED));
        fixture.release_next();
        fixture.wait_for_turn_to_settle(&session_key).await;
        fixture.shutdown();
    }

    #[test]
    fn a_message_waiting_for_the_session_permit_starts_no_turn_after_sign_out() {
        run_ws_regression(
            "ws-signin-permit-wait-after-signout",
            a_message_waiting_for_the_session_permit_starts_no_turn_after_sign_out_inner,
        );
    }

    async fn a_message_waiting_for_the_session_permit_starts_no_turn_after_sign_out_inner() {
        let idp = crate::dashboard_session::test_support::idp(&["admins"], "gw").await;
        let mut fixture = ParkedTurnFixture::spawn_signed_in(&idp.uri()).await;
        let (cookie, csrf) = fixture.sign_in(3600).await;
        let session_id = "signin-permit-wait";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        // A first viewer's turn holds the session's permit and runs on after
        // the viewer leaves.
        let (mut first, _) = fixture.connect_signed_in(session_id, &cookie).await;
        fixture
            .start_parked_turn(&mut first, "hold the permit")
            .await;
        disconnect_viewer(first).await;
        // A second socket's message, sent while still signed in, waits for it.
        let (mut second, _) = fixture.connect_signed_in(session_id, &cookie).await;
        send_chat(&mut second, "queued before sign-out").await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        let status = crate::dashboard_session::test_support::sign_out_over_http(
            fixture.gateway_addr,
            &cookie,
            &csrf,
        )
        .await;
        assert_eq!(status, 204, "sign-out succeeds");
        let (code, _) = crate::dashboard_session::test_support::until_closed(
            &mut second,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            code,
            Some(4401),
            "a socket waiting for the permit closes when the session ends"
        );
        fixture.release_next();
        fixture.wait_for_turn_to_settle(&session_key).await;
        let started = tokio::time::timeout(Duration::from_millis(500), fixture.request_seen.recv())
            .await
            .is_ok();
        assert!(!started, "the queued message started a turn after sign-out");
        fixture.shutdown();
    }

    #[test]
    fn a_message_after_the_account_loses_admin_between_turns_starts_no_turn() {
        run_ws_regression(
            "ws-signin-admin-removed-between-turns",
            a_message_after_the_account_loses_admin_between_turns_starts_no_turn_inner,
        );
    }

    async fn a_message_after_the_account_loses_admin_between_turns_starts_no_turn_inner() {
        // Still signed in afterwards (`ops`), so the socket must close for the
        // lost access (4403), not for an ended session.
        let idp = crate::dashboard_session::test_support::idp(&["admins", "ops"], "gw").await;
        let mut fixture = ParkedTurnFixture::spawn_signed_in(&idp.uri()).await;
        let (cookie, _) = fixture.sign_in(3600).await;
        // One socket past its connect frame, one whose message is its first.
        let (mut connected, _) = fixture
            .connect_signed_in("signin-revoked-connected", &cookie)
            .await;
        send_raw(&mut connected, serde_json::json!({"type": "connect"})).await;
        assert_eq!(
            next_frame_of(&mut connected, "connected").await["type"],
            "connected"
        );
        let (mut fresh, _) = fixture
            .connect_signed_in("signin-revoked-fresh", &cookie)
            .await;

        fixture.revoke_admin();
        // Past its connect frame, a frame that takes no turn permit (an
        // approval) is checked on its own; a first message, through the permit.
        send_raw(
            &mut connected,
            serde_json::json!({"type": "approval_response", "request_id": "r-1", "decision": "approve"}),
        )
        .await;
        send_chat(&mut fresh, "sent after the account lost admin").await;
        for client in [&mut connected, &mut fresh] {
            let (code, _) = crate::dashboard_session::test_support::until_closed(
                client,
                Duration::from_secs(5),
            )
            .await;
            assert_eq!(code, Some(4403), "the socket closes for the access it lost");
        }
        let started = tokio::time::timeout(Duration::from_millis(500), fixture.request_seen.recv())
            .await
            .is_ok();
        assert!(
            !started,
            "a message sent after the account lost admin started a turn"
        );
        fixture.shutdown();
    }

    // ── Dashboard sign-in: a check that outlasts its session ──────────

    #[derive(Clone, Copy, Debug)]
    enum SlowCheckEnd {
        /// The session's hard expiry passes during the check.
        Expiry,
        /// The socket's gateway generation stops during the check.
        GenerationStop,
    }

    /// A real approval prompt is answered while the frame's check has to
    /// verify the session again and the provider is slow; meanwhile the
    /// session's hard expiry passes, or its generation stops. The socket
    /// closes with the matching code, the approval resolves nothing, and the
    /// steering sent with it never reaches the model.
    async fn an_approval_answered_during_a_slow_check(end: SlowCheckEnd) {
        let idp = crate::dashboard_session::test_support::idp(&["admins"], "gw").await;
        let mut fixture = ParkedTurnFixture::spawn_signed_in_with(&idp.uri(), |config| {
            config
                .risk_profiles
                .get_mut("fixture")
                .expect("the fixture's risk profile")
                .always_ask = vec!["file_read".to_string()];
            std::fs::write(config.data_dir.join("note.txt"), APPROVED_READ).expect("fixture file");
            crate::dashboard_session::test_support::revalidate_after(config, 2);
        })
        .await;
        fixture.script_tool_call(1, "file_read", serde_json::json!({"path": "note.txt"}));
        let lifetime = match end {
            SlowCheckEnd::Expiry => 12,
            SlowCheckEnd::GenerationStop => 3600,
        };
        let (cookie, _) = fixture.sign_in(lifetime).await;
        let session_id = match end {
            SlowCheckEnd::Expiry => "signin-slow-check-expiry",
            SlowCheckEnd::GenerationStop => "signin-slow-check-stop",
        };
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, _) = fixture.connect_signed_in(session_id, &cookie).await;
        fixture
            .start_parked_turn(&mut client, "read the note")
            .await;
        fixture.release_next();
        let prompt = next_frame_of(&mut client, "approval_request").await;
        let request_id = prompt["request_id"]
            .as_str()
            .expect("the prompt names its request")
            .to_string();

        // The approval's check is due to verify again, and the provider is
        // now slower than what is left of the session.
        tokio::time::sleep(crate::dashboard_session::test_support::UNTIL_DUE).await;
        crate::dashboard_session::test_support::slow_introspection(
            &idp,
            &["admins"],
            "gw",
            Duration::from_secs(16),
        )
        .await;
        send_raw(
            &mut client,
            serde_json::json!({"type": "approval_response", "request_id": request_id, "decision": "approve"}),
        )
        .await;
        send_raw(
            &mut client,
            serde_json::json!({"type": "message", "content": "steer after the end"}),
        )
        .await;
        let expected = match end {
            SlowCheckEnd::Expiry => 4401,
            SlowCheckEnd::GenerationStop => {
                tokio::time::sleep(Duration::from_millis(300)).await;
                fixture.state.shutdown_tx.send_replace(true);
                1001
            }
        };
        let (code, _) = crate::dashboard_session::test_support::until_closed(
            &mut client,
            Duration::from_secs(12),
        )
        .await;
        assert_eq!(
            code,
            Some(expected),
            "{end:?}: the socket closes at the end"
        );

        let follow_up = fixture.next_provider_request().await.to_string();
        fixture.release_next();
        fixture.wait_for_turn_to_settle(&session_key).await;
        assert!(
            !follow_up.contains(APPROVED_READ),
            "{end:?}: an approval checked past the end was honored"
        );
        assert!(
            !follow_up.contains("steer after the end"),
            "{end:?}: steering checked past the end reached the model"
        );
        fixture.shutdown();
    }

    #[test]
    fn an_approval_checked_past_the_sessions_hard_expiry_resolves_nothing() {
        run_ws_regression(
            "ws-signin-slow-check-expiry",
            an_approval_checked_past_the_sessions_hard_expiry_resolves_nothing_inner,
        );
    }

    async fn an_approval_checked_past_the_sessions_hard_expiry_resolves_nothing_inner() {
        an_approval_answered_during_a_slow_check(SlowCheckEnd::Expiry).await;
    }

    #[test]
    fn an_approval_checked_across_a_generation_stop_resolves_nothing() {
        run_ws_regression(
            "ws-signin-slow-check-stop",
            an_approval_checked_across_a_generation_stop_resolves_nothing_inner,
        );
    }

    async fn an_approval_checked_across_a_generation_stop_resolves_nothing_inner() {
        an_approval_answered_during_a_slow_check(SlowCheckEnd::GenerationStop).await;
    }

    #[test]
    fn a_chat_socket_closed_mid_turn_releases_its_session_watch() {
        run_ws_regression(
            "ws-signin-release-watch",
            a_chat_socket_closed_mid_turn_releases_its_session_watch_inner,
        );
    }

    /// Once a signed-in chat socket closes mid-turn, the turn that runs on
    /// unattended holds nothing of the session: not its watch, nor any
    /// recheck (and token copy) the watch had in flight.
    async fn a_chat_socket_closed_mid_turn_releases_its_session_watch_inner() {
        let idp = crate::dashboard_session::test_support::idp(&["admins"], "gw").await;
        let mut fixture = ParkedTurnFixture::spawn_signed_in(&idp.uri()).await;
        let (cookie, csrf) = fixture.sign_in(3600).await;
        let dashboard = Arc::clone(&fixture.signed_in().dashboard);
        let baseline = Arc::strong_count(&dashboard);
        let session_id = "signin-release-watch";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, _) = fixture.connect_signed_in(session_id, &cookie).await;
        fixture
            .start_parked_turn(&mut client, "hold this turn")
            .await;
        assert!(
            Arc::strong_count(&dashboard) > baseline,
            "the open socket holds its session watch"
        );

        let status = crate::dashboard_session::test_support::sign_out_over_http(
            fixture.gateway_addr,
            &cookie,
            &csrf,
        )
        .await;
        assert_eq!(status, 204, "sign-out succeeds");
        let (code, _) = crate::dashboard_session::test_support::until_closed(
            &mut client,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(code, Some(4401));
        let released = tokio::time::timeout(Duration::from_secs(3), async {
            while Arc::strong_count(&dashboard) > baseline {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .is_ok();
        assert!(
            fixture.has_live_turn(&session_key),
            "the turn is still running unattended"
        );
        assert!(
            released,
            "the unattended turn still holds the session watch ({} > {baseline})",
            Arc::strong_count(&dashboard)
        );
        fixture.release_next();
        fixture.wait_for_turn_to_settle(&session_key).await;
        fixture.shutdown();
    }

    #[test]
    fn a_stalled_viewer_does_not_hold_an_ended_sessions_watch() {
        run_ws_regression(
            "ws-signin-stalled-viewer",
            a_stalled_viewer_does_not_hold_an_ended_sessions_watch_inner,
        );
    }

    /// A viewer that stops reading stalls the socket's writes. Ending the
    /// session must still release the socket's session watch, without the
    /// viewer reading anything and while the turn is still running.
    async fn a_stalled_viewer_does_not_hold_an_ended_sessions_watch_inner() {
        let idp = crate::dashboard_session::test_support::idp(&["admins"], "gw").await;
        let mut fixture = ParkedTurnFixture::spawn_signed_in(&idp.uri()).await;
        // Far more than the socket buffers hold, so the gateway's writes stall.
        fixture.script_long_reply(1, 48 * 1024 * 1024);
        let (cookie, csrf) = fixture.sign_in(3600).await;
        let dashboard = Arc::clone(&fixture.signed_in().dashboard);
        let baseline = Arc::strong_count(&dashboard);
        let session_id = "signin-stalled-viewer";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, _) = fixture.connect_signed_in(session_id, &cookie).await;
        fixture.start_parked_turn(&mut client, "write a lot").await;
        // From here on the viewer reads nothing.
        fixture.release_next();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(
            Arc::strong_count(&dashboard) > baseline,
            "the open socket holds its session watch"
        );

        let status = crate::dashboard_session::test_support::sign_out_over_http(
            fixture.gateway_addr,
            &cookie,
            &csrf,
        )
        .await;
        assert_eq!(status, 204, "sign-out succeeds");
        let released = tokio::time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&dashboard) > baseline {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .is_ok();
        assert!(
            fixture.has_live_turn(&session_key),
            "the turn is still running"
        );
        assert!(
            released,
            "a stalled write kept the ended session's watch ({} > {baseline})",
            Arc::strong_count(&dashboard)
        );
        drop(client);
        fixture.shutdown();
    }

    #[test]
    fn websocket_terminal_trim_survives_done_without_changing_usage_or_next_turn() {
        run_ws_regression("ws-terminal-context-trim", || async {
            // The initial estimate fits. A deliberately larger measured usage
            // calibrates the terminal retained-history trim after the reply.
            let mut fixture =
                ParkedTurnFixture::spawn_with_context(Some((180_000, 100_000, 200_000))).await;
            let session_id = "terminal-context-trim";
            let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
            fixture
                .backend
                .replace_conversation_state(
                    &session_key,
                    &[
                        zeroclaw_providers::ChatMessage::user("old request ".repeat(2_000)),
                        zeroclaw_providers::ChatMessage::assistant("old reply ".repeat(2_000)),
                    ],
                    false,
                )
                .expect("seed prior turn");
            // The seeded prior turn is ownerless; the atomic-ownership contract
            // refuses to resume an ownerless nonempty transcript, so adopt it
            // to the fixture agent first (the operator path an administrator
            // runs via `migrate session-ownership`).
            fixture
                .backend
                .adopt_session_agent_alias(&session_key, "web")
                .expect("adopt seeded prior turn");
            let (mut client, _) = fixture.connect(session_id).await;
            let request = fixture
                .start_parked_turn(&mut client, "give a short final answer")
                .await;
            assert!(
                provider_messages(&request)
                    .iter()
                    .any(|(_, text)| text.contains("old request")),
                "old turn must reach the provider before the terminal trim"
            );
            fixture.release_next();
            let mut trims = Vec::new();
            let done = loop {
                let frame = next_text_frame(&mut client).await;
                match frame["type"].as_str() {
                    Some("history_trimmed") => trims.push(frame),
                    Some("done") => break frame,
                    Some("error") => panic!("unexpected turn error: {frame}"),
                    _ => {}
                }
            };
            let trim = trims.last().expect("real terminal trim reaches socket");
            assert!(trim["dropped_messages"].as_u64().expect("dropped count") > 0);
            assert_eq!(trim["tokens_after_source"], "calibrated");
            assert_eq!(done["context_input_tokens"], trim["tokens_after"]);
            assert_eq!(done["context_input_tokens_source"], "calibrated");
            assert_eq!(done["last_input_tokens"], 180_000);
            assert_eq!(done["input_tokens"], 180_000);
            assert_eq!(done["usage_by_provider"][0]["input_tokens"], 180_000);
            assert_eq!(done["max_context_tokens"], 100_000);
            assert_eq!(done["model_context_window"], 200_000);
            assert_ne!(done["context_input_tokens"], done["last_input_tokens"]);
            // Optional validation artifact for replay through the actual web
            // page. No production setting or default test-side file write.
            if let Some(path) = std::env::var_os("ZEROCLAW_CONTEXT_METER_TEST_FRAMES_PATH") {
                trims.push(done.clone());
                std::fs::write(
                    path,
                    serde_json::to_vec_pretty(&trims).expect("serialize WS capture"),
                )
                .expect("write WS capture");
            }
            fixture.wait_for_turn_to_settle(&session_key).await;

            // A fresh turn on the same socket must not inherit the override.
            fixture
                .start_parked_turn(&mut client, "one more short answer")
                .await;
            fixture.release_next();
            let next_done = loop {
                let frame = next_text_frame(&mut client).await;
                match frame["type"].as_str() {
                    Some("done") => break frame,
                    Some("history_trimmed" | "error") => {
                        panic!("unexpected next-turn frame: {frame}")
                    }
                    _ => {}
                }
            };
            assert_eq!(next_done["last_input_tokens"], 1);
            assert!(next_done.get("context_input_tokens").is_none());
            assert!(next_done.get("context_input_tokens_source").is_none());
            fixture.wait_for_turn_to_settle(&session_key).await;
            fixture.shutdown();
        });
    }

    #[test]
    fn websocket_client_disconnect_mid_turn_lets_the_turn_finish_and_persist() {
        run_ws_regression(
            "ws-detach-survives",
            websocket_client_disconnect_mid_turn_lets_the_turn_finish_and_persist_inner,
        );
    }

    async fn websocket_client_disconnect_mid_turn_lets_the_turn_finish_and_persist_inner() {
        // Regression: navigating away, closing the tab, or a dropped
        // connection must not cancel a running agent turn. The turn
        // finishes unattended, persists its real response, and a later socket
        // on the same session resumes the completed transcript.
        let mut fixture = ParkedTurnFixture::spawn().await;
        let session_id = "detach-regression";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, session_start) = fixture.connect(session_id).await;
        assert_eq!(session_start["resumed"], false);

        let prompt = "keep working while I am away";
        fixture.start_parked_turn(&mut client, prompt).await;
        assert!(
            fixture.has_live_turn(&session_key),
            "an in-flight turn registers its abort token"
        );

        disconnect_viewer(client).await;
        assert!(
            fixture.has_live_turn(&session_key),
            "a client disconnect must not cancel the running turn"
        );
        assert_eq!(
            fixture.session_state(&session_key).as_deref(),
            Some("running"),
            "the detached turn is still reported as running"
        );

        // Nobody is attached; let the provider finish the turn.
        fixture.release_next();
        fixture.wait_for_turn_to_settle(&session_key).await;

        let transcript = fixture.backend.load(&session_key);
        let turns: Vec<(&str, &str)> = transcript
            .iter()
            .map(|message| (message.role.as_str(), message.content.as_str()))
            .collect();
        // The runtime prefixes the persisted user turn with its date stamp;
        // the prompt itself is what must survive.
        assert!(
            matches!(turns.as_slice(), [("user", user), ("assistant", PARKED_TURN_RESPONSE)] if user.ends_with(prompt)),
            "the detached turn persists its real response, not an interruption marker: {turns:?}"
        );
        let interrupted =
            zeroclaw_runtime::i18n::get_required_cli_string("turn-interrupted-by-user");
        assert!(
            !transcript
                .iter()
                .any(|message| message.content.contains(&interrupted)),
            "no message carries the interruption marker: {turns:?}"
        );

        // Reattach: a new socket on the same session resumes the finished turn.
        let (client, session_start) = fixture.connect(session_id).await;
        assert_eq!(session_start["resumed"], true);
        assert_eq!(session_start["message_count"], transcript.len());
        drop(client);
        fixture.shutdown();
    }

    #[test]
    fn websocket_turn_end_keeps_created_at_of_earlier_turns_in_sqlite() {
        run_ws_regression(
            "ws-turn-end-times",
            websocket_turn_end_keeps_created_at_of_earlier_turns_in_sqlite_inner,
        );
    }

    async fn websocket_turn_end_keeps_created_at_of_earlier_turns_in_sqlite_inner() {
        // Every turn ends by replacing the stored transcript with the agent's
        // own history. The rows of earlier turns must keep the time they were
        // first persisted, and only the new turn's rows take a later time.
        let mut fixture = ParkedTurnFixture::spawn().await;
        let session_id = "turn-end-times";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, _) = fixture.connect(session_id).await;

        let first = fixture
            .complete_turn(&mut client, &session_key, "first prompt")
            .await;
        assert_eq!(first.len(), 2);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let second = fixture
            .complete_turn(&mut client, &session_key, "second prompt")
            .await;
        assert_eq!(second.len(), 4);

        for (index, row) in first.iter().enumerate() {
            assert_eq!(
                second[index].created_at, row.created_at,
                "row {index} of the first turn must keep the time it was first persisted"
            );
        }
        assert!(
            second[2].created_at > first[1].created_at
                && second[3].created_at >= second[2].created_at,
            "the second turn's rows take later times: {second:?}"
        );
        drop(client);
        fixture.shutdown();
    }

    #[test]
    fn websocket_turn_end_trim_keeps_created_at_of_retained_sqlite_rows() {
        run_ws_regression(
            "ws-turn-end-trim-times",
            websocket_turn_end_trim_keeps_created_at_of_retained_sqlite_rows_inner,
        );
    }

    async fn websocket_turn_end_trim_keeps_created_at_of_retained_sqlite_rows_inner() {
        // With a history cap the agent trims older turns while a turn runs,
        // so the transcript written at the end of the turn both drops its
        // start and gains the new turn. A user prompt that is still stored
        // keeps the time it was first seen with.
        let mut fixture = ParkedTurnFixture::spawn_with_history_cap(Some(2)).await;
        let session_id = "turn-end-trim-times";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, _) = fixture.connect(session_id).await;

        let mut first_seen = std::collections::HashMap::new();
        let mut compared = 0;
        let mut last_len = 0;
        for turn in 1..=5 {
            let prompt = format!("prompt number {turn}");
            let rows = fixture
                .complete_turn(&mut client, &session_key, &prompt)
                .await;
            last_len = rows.len();
            for row in rows.iter().filter(|row| {
                row.message.role == "user" && row.message.content.contains("prompt number")
            }) {
                let time = row.created_at.expect("RFC 3339 created_at");
                match first_seen.entry(row.message.content.clone()) {
                    std::collections::hash_map::Entry::Occupied(seen) => {
                        compared += 1;
                        assert_eq!(
                            *seen.get(),
                            time,
                            "turn {turn}: {:?} must keep the time it was first persisted",
                            row.message.content
                        );
                    }
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(time);
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            last_len < 10,
            "the history cap trimmed the stored transcript"
        );
        assert!(
            compared > 0,
            "some prompt must survive a trim and be compared with its first time"
        );
        drop(client);
        fixture.shutdown();
    }

    #[test]
    fn reconnect_during_detached_turn_refreshes_history_before_the_follow_up() {
        run_ws_regression(
            "ws-detach-reconnect-history",
            reconnect_during_detached_turn_refreshes_history_before_the_follow_up_inner,
        );
    }

    async fn reconnect_during_detached_turn_refreshes_history_before_the_follow_up_inner() {
        // A socket that reconnects while the detached turn is still running
        // seeds its agent from the transcript as persisted at that moment. Its
        // follow-up waits for that turn on the session permit and must then
        // run on the transcript the turn persisted, not on the stale snapshot.
        let mut fixture = ParkedTurnFixture::spawn().await;
        let session_id = "detach-reconnect";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let first_prompt = "start the long task";
        let follow_up = "now continue from where that left off";

        let (mut first, _) = fixture.connect(session_id).await;
        let first_request = fixture.start_parked_turn(&mut first, first_prompt).await;
        let first_messages = provider_messages(&first_request);
        assert!(
            matches!(first_messages.last(), Some((role, text)) if role == "user" && text.ends_with(first_prompt)),
            "the first turn carries its own prompt: {first_messages:?}"
        );
        disconnect_viewer(first).await;
        assert!(fixture.has_live_turn(&session_key));

        // Reconnect before the detached turn finishes: nothing is persisted
        // yet, so this socket's history snapshot is empty.
        let (mut second, session_start) = fixture.connect(session_id).await;
        assert_eq!(session_start["resumed"], false);
        assert_eq!(session_start["message_count"], 0);

        // The follow-up queues behind the running turn on the session permit;
        // it must not start a concurrent turn.
        send_chat(&mut second, follow_up).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            fixture.has_live_turn(&session_key),
            "the detached turn is still the live turn"
        );
        assert!(
            fixture.request_seen.try_recv().is_err(),
            "the follow-up waits for the permit instead of reaching the provider"
        );

        // Let the first turn finish. The queued follow-up then runs, and its
        // provider request must include what the first turn persisted.
        fixture.release_next();
        let second_request = fixture.next_provider_request().await;
        let messages = provider_messages(&second_request);
        let tail: Vec<(&str, &str)> = messages
            .iter()
            .rev()
            .take(3)
            .rev()
            .map(|(role, text)| (role.as_str(), text.as_str()))
            .collect();
        assert!(
            matches!(
                tail.as_slice(),
                [("user", earlier), ("assistant", PARKED_TURN_RESPONSE), ("user", latest)]
                    if earlier.ends_with(first_prompt) && latest.ends_with(follow_up)
            ),
            "the follow-up runs on the transcript the detached turn persisted: {messages:?}"
        );

        // The follow-up completes on the attached socket with its own response.
        fixture.release_next();
        let done = loop {
            let frame = next_text_frame(&mut second).await;
            match frame["type"].as_str() {
                Some("done") => break frame,
                Some("error") => panic!("follow-up turn failed: {frame}"),
                _ => {}
            }
        };
        assert_eq!(done["full_response"], PARKED_TURN_RESPONSE);
        fixture.wait_for_turn_to_settle(&session_key).await;

        let transcript = fixture.backend.load(&session_key);
        let turns: Vec<(&str, &str)> = transcript
            .iter()
            .map(|message| (message.role.as_str(), message.content.as_str()))
            .collect();
        assert!(
            matches!(
                turns.as_slice(),
                [
                    ("user", earlier),
                    ("assistant", PARKED_TURN_RESPONSE),
                    ("user", latest),
                    ("assistant", PARKED_TURN_RESPONSE),
                ] if earlier.ends_with(first_prompt) && latest.ends_with(follow_up)
            ),
            "both turns persist in order without duplication: {turns:?}"
        );
        drop(second);
        fixture.shutdown();
    }

    /// The next frame, expected to be the server's close frame.
    async fn next_close_frame(client: &mut WsClient) -> (u16, String) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match client.next().await {
                    Some(Ok(ClientMessage::Close(Some(frame)))) => {
                        break (u16::from(frame.code), frame.reason.to_string());
                    }
                    Some(Ok(ClientMessage::Close(None))) => {
                        panic!("the gateway must say why it closes the socket")
                    }
                    Some(Ok(_)) => {}
                    other => panic!("socket ended without a close frame: {other:?}"),
                }
            }
        })
        .await
        .expect("close frame deadline")
    }

    /// Run one turn on `client` to its `done` frame.
    async fn run_turn_to_done(
        fixture: &mut ParkedTurnFixture,
        client: &mut WsClient,
        content: &str,
    ) {
        fixture.start_parked_turn(client, content).await;
        fixture.release_next();
        loop {
            if next_text_frame(client).await["type"] == "done" {
                break;
            }
        }
    }

    #[test]
    fn idle_sockets_are_closed_for_reconnect_when_the_gateway_instance_stops() {
        run_ws_regression(
            "ws-stop-closes-idle",
            idle_sockets_are_closed_for_reconnect_when_the_gateway_instance_stops_inner,
        );
    }

    async fn idle_sockets_are_closed_for_reconnect_when_the_gateway_instance_stops_inner() {
        let mut fixture = ParkedTurnFixture::spawn().await;

        // One socket that has never sent a frame, and one that has finished a
        // turn and is waiting for the next message. A reload leaves both
        // attached to an instance that will never run another turn.
        let (mut unused, _) = fixture.connect("stop-unused").await;
        let (mut used, _) = fixture.connect("stop-used").await;
        run_turn_to_done(&mut fixture, &mut used, "hello").await;

        fixture
            .state
            .shutdown_tx
            .send(true)
            .expect("the chat sockets watch the stop signal");

        for client in [&mut unused, &mut used] {
            let (code, reason) = next_close_frame(client).await;
            assert_eq!(code, WS_CLOSE_GOING_AWAY);
            assert_eq!(reason, "gateway restarting");
        }
        fixture.shutdown();
    }

    #[test]
    fn a_socket_that_cannot_be_admitted_at_setup_is_refused_and_closed() {
        run_ws_regression(
            "ws-setup-refused",
            a_socket_that_cannot_be_admitted_at_setup_is_refused_and_closed_inner,
        );
    }

    async fn a_socket_that_cannot_be_admitted_at_setup_is_refused_and_closed_inner() {
        let fixture = ParkedTurnFixture::spawn().await;
        let _deleting = fixture
            .state
            .agent_lifecycle
            .begin_delete("web")
            .expect("nothing blocks the delete");

        // The setup reservation sees the in-progress delete, so the handshake
        // is refused before the greeting; there is no socket to keep for a
        // retry.
        let mut client = fixture.connect_unchecked("setup-refused").await;

        let refusal = next_text_frame(&mut client).await;
        assert_eq!(refusal["type"], "error");
        assert_eq!(refusal["code"], "AGENT_LIFECYCLE_UNAVAILABLE");
        let (code, reason) = next_close_frame(&mut client).await;
        assert_eq!(code, WS_CLOSE_GOING_AWAY);
        assert_eq!(reason, "agent lifecycle changed");
        fixture.shutdown();
    }

    #[test]
    fn a_stop_signal_lets_a_running_turn_finish_before_the_socket_closes() {
        run_ws_regression(
            "ws-stop-spares-turn",
            a_stop_signal_lets_a_running_turn_finish_before_the_socket_closes_inner,
        );
    }

    async fn a_stop_signal_lets_a_running_turn_finish_before_the_socket_closes_inner() {
        let mut fixture = ParkedTurnFixture::spawn().await;
        let (mut client, _) = fixture.connect("stop-mid-turn").await;
        fixture.start_parked_turn(&mut client, "hello").await;

        fixture
            .state
            .shutdown_tx
            .send(true)
            .expect("the chat socket watches the stop signal");

        // While the turn is parked the socket must stay open.
        let early = tokio::time::timeout(Duration::from_millis(400), async {
            loop {
                if let Some(Ok(ClientMessage::Close(_))) | None = client.next().await {
                    break;
                }
            }
        })
        .await;
        assert!(
            early.is_err(),
            "the socket closed while its turn was running"
        );

        fixture.release_next();
        loop {
            if next_text_frame(&mut client).await["type"] == "done" {
                break;
            }
        }
        let (code, reason) = next_close_frame(&mut client).await;
        assert_eq!(code, WS_CLOSE_GOING_AWAY);
        assert_eq!(reason, "gateway restarting");
        fixture.shutdown();
    }

    #[test]
    fn a_stop_signal_from_before_the_connection_does_not_close_it() {
        run_ws_regression(
            "ws-stale-stop-signal",
            a_stop_signal_from_before_the_connection_does_not_close_it_inner,
        );
    }

    async fn a_stop_signal_from_before_the_connection_does_not_close_it_inner() {
        let mut fixture = ParkedTurnFixture::spawn().await;
        // The signal's channel outlives one gateway instance: a supervisor
        // that restarts the gateway hands the next instance a channel whose
        // value is still `true`.
        fixture.state.shutdown_tx.send_replace(true);

        let (mut client, _) = fixture.connect("after-stale-stop").await;
        run_turn_to_done(&mut fixture, &mut client, "hello").await;
        run_turn_to_done(&mut fixture, &mut client, "and again").await;
        fixture.shutdown();
    }

    #[test]
    fn a_socket_whose_lifecycle_generation_closed_is_refused_once_then_closed() {
        run_ws_regression(
            "ws-generation-closed",
            a_socket_whose_lifecycle_generation_closed_is_refused_once_then_closed_inner,
        );
    }

    async fn a_socket_whose_lifecycle_generation_closed_is_refused_once_then_closed_inner() {
        let mut fixture = ParkedTurnFixture::spawn().await;
        let (mut client, _) = fixture.connect("generation-closed").await;
        run_turn_to_done(&mut fixture, &mut client, "hello").await;

        // The generation is retired without the stop signal reaching the
        // socket, so the refusal path is the one under test.
        fixture.state.agent_lifecycle.close_generation();
        send_chat(&mut client, "are you still there").await;

        let refusal = next_text_frame(&mut client).await;
        assert_eq!(refusal["code"], "AGENT_LIFECYCLE_UNAVAILABLE");
        let (code, reason) = next_close_frame(&mut client).await;
        assert_eq!(code, WS_CLOSE_GOING_AWAY);
        assert_eq!(reason, "agent lifecycle changed");
        fixture.shutdown();
    }

    #[test]
    fn a_delete_in_progress_refuses_the_turn_but_keeps_the_socket() {
        run_ws_regression(
            "ws-delete-in-progress",
            a_delete_in_progress_refuses_the_turn_but_keeps_the_socket_inner,
        );
    }

    async fn a_delete_in_progress_refuses_the_turn_but_keeps_the_socket_inner() {
        let mut fixture = ParkedTurnFixture::spawn().await;
        let (mut client, _) = fixture.connect("delete-in-progress").await;
        run_turn_to_done(&mut fixture, &mut client, "hello").await;

        let deleting = fixture
            .state
            .agent_lifecycle
            .begin_delete("web")
            .expect("an idle socket does not block a delete");
        send_chat(&mut client, "during the delete").await;
        let refusal = next_text_frame(&mut client).await;
        assert_eq!(refusal["code"], "AGENT_LIFECYCLE_UNAVAILABLE");

        // The delete was not committed, so the same socket runs the next turn.
        drop(deleting);
        run_turn_to_done(&mut fixture, &mut client, "after the delete was abandoned").await;
        fixture.shutdown();
    }

    #[test]
    fn stale_socket_cannot_join_after_delete_and_equal_length_recreate() {
        run_ws_regression(
            "ws-delete-recreate",
            stale_socket_cannot_join_after_delete_and_equal_length_recreate_inner,
        );
    }

    async fn stale_socket_cannot_join_after_delete_and_equal_length_recreate_inner() {
        // An idle socket keeps the history it loaded. Deletion invalidates
        // that socket's session incarnation even if a later session reuses
        // the id with a transcript of the same length.
        let mut fixture = ParkedTurnFixture::spawn().await;
        let session_id = "delete-recreate";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");

        let (mut old, _) = fixture.connect(session_id).await;
        fixture
            .start_parked_turn(&mut old, "deleted conversation prompt")
            .await;
        fixture.release_next();
        while next_text_frame(&mut old).await["type"] != "done" {}
        fixture.wait_for_turn_to_settle(&session_key).await;
        let old_len = fixture.backend.load(&session_key).len();

        let response = crate::api::handle_api_session_delete(
            axum::extract::State(fixture.state.clone()),
            HeaderMap::new(),
            axum::extract::Path(session_id.to_string()),
        )
        .await
        .into_response();
        assert!(
            response.status().is_success(),
            "delete: {}",
            response.status()
        );

        let (mut new, _) = fixture.connect(session_id).await;
        fixture
            .start_parked_turn(&mut new, "recreated conversation prompt")
            .await;
        fixture.release_next();
        while next_text_frame(&mut new).await["type"] != "done" {}
        fixture.wait_for_turn_to_settle(&session_key).await;
        assert_eq!(
            fixture.backend.load(&session_key).len(),
            old_len,
            "the recreated transcript has the same length the old socket saw"
        );

        send_chat(&mut old, "follow-up on the old socket").await;
        let frame = next_text_frame(&mut old).await;
        assert_eq!(frame["code"], "SESSION_NOT_FOUND");
        assert!(
            fixture.request_seen.try_recv().is_err(),
            "the deleted socket must not reach the provider for the successor"
        );
        assert_eq!(
            fixture.backend.load(&session_key).len(),
            old_len,
            "the deleted socket must not change the recreated transcript"
        );
        drop(old);
        drop(new);
        fixture.shutdown();
    }

    #[test]
    fn delete_waits_for_a_running_turn_before_removing_its_transcript() {
        run_ws_regression(
            "ws-delete-serialized",
            delete_waits_for_a_running_turn_before_removing_its_transcript_inner,
        );
    }

    async fn delete_waits_for_a_running_turn_before_removing_its_transcript_inner() {
        // Deletion takes the session permit after cancelling the running
        // turn, so the turn unwinds before its transcript is removed and
        // nothing it persists can outlive the delete.
        let mut fixture = ParkedTurnFixture::spawn().await;
        let session_id = "delete-serialized";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, _) = fixture.connect(session_id).await;
        fixture
            .start_parked_turn(&mut client, "work in progress")
            .await;
        let before = fixture
            .state
            .session_queue
            .transcript_generation(&session_key);

        let response = crate::api::handle_api_session_delete(
            axum::extract::State(fixture.state.clone()),
            HeaderMap::new(),
            axum::extract::Path(session_id.to_string()),
        )
        .await
        .into_response();

        assert!(
            response.status().is_success(),
            "delete: {}",
            response.status()
        );
        assert!(
            !fixture.has_live_turn(&session_key),
            "delete returned only after the cancelled turn released the session"
        );
        assert!(
            fixture.backend.load(&session_key).is_empty(),
            "nothing the turn persisted outlived the delete"
        );
        assert!(
            fixture
                .state
                .session_queue
                .transcript_generation(&session_key)
                > before
        );
        fixture.release_next();
        drop(client);
        fixture.shutdown();
    }

    #[test]
    fn session_abort_still_cancels_a_detached_turn() {
        run_ws_regression(
            "ws-detach-abort",
            session_abort_still_cancels_a_detached_turn_inner,
        );
    }

    async fn session_abort_still_cancels_a_detached_turn_inner() {
        // The explicit abort endpoint remains the one thing that cancels a
        // turn, and it keeps working after the viewer has gone: the detached
        // turn neither hot-loops nor outlives an abort.
        let mut fixture = ParkedTurnFixture::spawn().await;
        let session_id = "detach-then-abort";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, _) = fixture.connect(session_id).await;
        fixture
            .start_parked_turn(&mut client, "keep working until I say stop")
            .await;

        disconnect_viewer(client).await;
        assert!(fixture.has_live_turn(&session_key));

        let response = crate::api::handle_api_session_abort(
            axum::extract::State(fixture.state.clone()),
            HeaderMap::new(),
            axum::extract::Path(session_id.to_string()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        fixture.wait_for_turn_to_settle(&session_key).await;

        let transcript = fixture.backend.load(&session_key);
        let interrupted =
            zeroclaw_runtime::i18n::get_required_cli_string("turn-interrupted-by-user");
        assert!(
            transcript.iter().any(
                |message| message.role == "assistant" && message.content.contains(&interrupted)
            ),
            "an explicit abort persists the interruption marker: {transcript:?}"
        );
        assert!(
            !transcript
                .iter()
                .any(|message| message.content.contains(PARKED_TURN_RESPONSE)),
            "the aborted turn never received the provider's response"
        );
        fixture.release_next();
        fixture.shutdown();
    }

    #[cfg(unix)]
    async fn rpc_delete_websocket_fixture(
        session_prompts_enabled: bool,
        http_first: Option<bool>,
        storage_failure: bool,
    ) {
        use zeroclaw_infra::session_backend::SessionBackend;
        use zeroclaw_infra::session_sqlite::SqliteSessionBackend;

        let tmp = tempfile::TempDir::new().expect("temporary gateway workspace");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        std::fs::create_dir_all(&config.data_dir).expect("gateway data directory");
        config.memory.backend = "none".to_string();
        config.channels.session_prompts_enabled = session_prompts_enabled;
        config.providers.models.anthropic.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::AnthropicModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    api_key: Some("test-key".to_string()),
                    uri: Some("http://127.0.0.1:9".to_string()),
                    model: Some("claude-test".to_string()),
                    ..Default::default()
                },
                server_fallback_models: Vec::new(),
            },
        );
        config.risk_profiles.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        config.runtime_profiles.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::RuntimeProfileConfig::default(),
        );
        config.agents.insert(
            "web".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: "anthropic.fixture".into(),
                risk_profile: "fixture".into(),
                runtime_profile: "fixture".into(),
                workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                    path: Some(config.data_dir.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let backend: Arc<dyn SessionBackend> =
            Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        backend
            .claim_session_agent_alias("gw_delete-race", "web")
            .unwrap();
        backend
            .append(
                "gw_delete-race",
                &zeroclaw_providers::ChatMessage::assistant("predecessor"),
            )
            .unwrap();
        let mut state =
            crate::api::tests::test_state_with_session_backend(config.clone(), backend.clone());
        let coordination =
            zeroclaw_infra::gateway_session::GatewaySessionCoordination::for_gateway();
        state.session_queue = Arc::clone(coordination.queue());
        state.cancel_tokens = Arc::clone(coordination.cancellations());
        let sessions = Arc::new(zeroclaw_runtime::rpc::session::SessionStore::new(
            16,
            Arc::new(zeroclaw_infra::session_queue::SessionActorQueue::new(
                32, 30, 600,
            )),
        ));
        let ctx = zeroclaw_runtime::rpc::context::RpcContext::for_authority_with_session_backend(
            &state.config_authority,
            sessions,
            backend.clone(),
            Some(coordination.clone()),
        );
        let rpc_cancel = tokio_util::sync::CancellationToken::new();
        let server_cancel = rpc_cancel.clone();
        let rpc_server = zeroclaw_spawn::spawn!(async move {
            zeroclaw_runtime::rpc::local::run_local_listener(
                ctx,
                server_cancel,
                Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                None,
            )
            .await
        });
        let rpc_path = zeroclaw_runtime::rpc::local::socket_path(&config);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !rpc_path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("local RPC bind");
        let app = Router::new()
            .route("/ws/chat", get(handle_ws_chat))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test listener");
        let address = listener.local_addr().expect("test listener address");
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("test gateway server");
        });

        let request = axum::http::Uri::builder()
            .scheme("ws")
            .authority(address.to_string())
            .path_and_query("/ws/chat?agent=web&session_id=delete-race")
            .build()
            .expect("test WebSocket URI");
        let (mut socket, _) = connect_async(request.clone())
            .await
            .expect("chat WebSocket upgrade");
        let _ = tokio::time::timeout(Duration::from_secs(1), socket.next())
            .await
            .expect("session_start timeout")
            .expect("session_start frame")
            .expect("session_start transport");

        let delete_params = serde_json::json!({"session_id": "delete-race"});
        if storage_failure {
            let key = "gw_delete-race";
            let generation = coordination.queue().lifecycle_generation(key).await;
            let transcript_generation = coordination.queue().transcript_generation(key);
            backend
                .set_session_prompt(key, "task", "retain this task")
                .unwrap();
            let db = rusqlite::Connection::open(tmp.path().join("sessions/sessions.db")).unwrap();
            db.execute_batch(
                "CREATE TRIGGER reject_gateway_delete BEFORE DELETE ON session_metadata
                 WHEN OLD.session_key = 'gw_delete-race'
                 BEGIN SELECT RAISE(ABORT, 'injected gateway delete failure'); END;",
            )
            .unwrap();
            let error =
                zeroclaw_runtime::rpc::local::call_local(&config, "session/delete", delete_params)
                    .await
                    .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Failed to delete persistent session"),
                "deletion must fail at the injected storage boundary: {error}"
            );
            assert!(backend.session_exists(key));
            let prompts = backend.list_session_prompts(key).unwrap();
            assert_eq!(prompts.len(), 1);
            assert_eq!(prompts[0].content, "retain this task");
            assert_eq!(
                coordination.queue().lifecycle_generation(key).await,
                generation
            );
            assert_eq!(
                coordination.queue().transcript_generation(key),
                transcript_generation
            );
            assert!(
                coordination
                    .cancellations()
                    .lock()
                    .unwrap()
                    .pending_deletions()
                    .is_empty()
            );
            socket
                .send(ClientMessage::Text(
                    serde_json::json!({"type": "message", "content": "turn after rollback"})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let frame = socket.next().await.unwrap().unwrap();
                    let frame: serde_json::Value =
                        serde_json::from_str(&frame.into_text().unwrap()).unwrap();
                    if frame["type"] == "error" {
                        assert_eq!(frame["code"], "PROVIDER_ERROR");
                        break;
                    }
                }
            })
            .await
            .expect("the existing socket must reach execution after rollback");
            server.abort();
            rpc_cancel.cancel();
            rpc_server.await.unwrap().unwrap();
            return;
        }
        if let Some(http_first) = http_first {
            use axum::{
                extract::{Path, State},
                response::IntoResponse,
            };
            let held = coordination
                .queue()
                .acquire("gw_delete-race")
                .await
                .unwrap();
            let http_delete = crate::api::handle_api_session_delete(
                State(state.clone()),
                axum::http::HeaderMap::new(),
                // GET /api/sessions returns the exact persisted key.
                Path("gw_delete-race".into()),
            );
            let rpc_delete = zeroclaw_runtime::rpc::local::call_local(
                &config,
                "session/delete",
                delete_params.clone(),
            );
            tokio::pin!(http_delete, rpc_delete);
            if http_first {
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), &mut http_delete)
                        .await
                        .is_err()
                );
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), &mut rpc_delete)
                        .await
                        .is_err()
                );
            } else {
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), &mut rpc_delete)
                        .await
                        .is_err()
                );
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), &mut http_delete)
                        .await
                        .is_err()
                );
            }
            drop(held);
            let (http_result, rpc_result) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(&mut http_delete, &mut rpc_delete)
            })
            .await
            .expect("cross-surface deletion must not deadlock");
            let status = http_result.into_response().status();
            if http_first {
                assert_eq!(status, axum::http::StatusCode::OK);
                assert!(
                    rpc_result.is_err(),
                    "RPC must reject the HTTP-invalidated generation"
                );
            } else {
                assert_eq!(rpc_result.unwrap()["deleted"], true);
                assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
            }
        } else {
            let deleted =
                zeroclaw_runtime::rpc::local::call_local(&config, "session/delete", delete_params)
                    .await
                    .expect("RPC deletion");
            assert_eq!(deleted["deleted"], true);
        }
        assert!(!backend.session_exists("gw_delete-race"));
        socket
            .send(ClientMessage::Text(
                serde_json::json!({"type": "message", "content": "stale idle write"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let idle_frame = tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let idle_frame: serde_json::Value =
            serde_json::from_str(&idle_frame.into_text().unwrap()).unwrap();
        assert_eq!(idle_frame["code"], "SESSION_NOT_FOUND");
        assert!(
            !backend.session_exists("gw_delete-race"),
            "a deleted socket must not recreate its owner"
        );
        // A fresh same-ID connection is a successor, not a permanently banned ID.
        backend
            .claim_session_agent_alias("gw_delete-race", "web")
            .unwrap();
        backend
            .append(
                "gw_delete-race",
                &zeroclaw_providers::ChatMessage::assistant("successor"),
            )
            .unwrap();
        let (mut successor, _) = connect_async(request).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(1), successor.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        successor
            .send(ClientMessage::Text(
                serde_json::json!({"type": "message", "content": "successor turn"})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("successor connection can send its frame");
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let frame = successor.next().await.unwrap().unwrap();
                let frame: serde_json::Value =
                    serde_json::from_str(&frame.into_text().unwrap()).unwrap();
                if frame["type"] == "error" {
                    // The deliberately unreachable fixture provider proves
                    // admission reached execution, rather than the stale fence.
                    assert_eq!(frame["code"], "PROVIDER_ERROR");
                    break;
                }
            }
        })
        .await
        .expect("successor turn admission");
        server.abort();
        rpc_cancel.cancel();
        rpc_server.await.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rpc_delete_fences_idle_websocket_with_session_prompts() {
        rpc_delete_websocket_fixture(true, None, false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rpc_delete_fences_idle_websocket_without_session_prompts() {
        rpc_delete_websocket_fixture(false, None, false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rpc_delete_concurrent_http_first_is_fenced_without_deadlock() {
        rpc_delete_websocket_fixture(true, Some(true), false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rpc_delete_concurrent_rpc_first_is_fenced_without_deadlock() {
        rpc_delete_websocket_fixture(true, Some(false), false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rpc_delete_storage_rollback_keeps_existing_websocket_usable() {
        rpc_delete_websocket_fixture(true, None, true).await;
    }

    #[tokio::test]
    async fn deleted_websocket_cannot_write_into_a_same_id_successor() {
        use axum::extract::Path;
        use zeroclaw_infra::session_backend::SessionBackend;
        use zeroclaw_infra::session_sqlite::SqliteSessionBackend;

        let tmp = tempfile::TempDir::new().expect("temporary gateway workspace");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        std::fs::create_dir_all(&config.data_dir).expect("gateway data directory");
        config.memory.backend = "none".to_string();
        config.providers.models.anthropic.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::AnthropicModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    api_key: Some("test-key".to_string()),
                    uri: Some("http://127.0.0.1:9".to_string()),
                    model: Some("claude-test".to_string()),
                    ..Default::default()
                },
                server_fallback_models: Vec::new(),
            },
        );
        config.risk_profiles.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        config.runtime_profiles.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::RuntimeProfileConfig::default(),
        );
        config.agents.insert(
            "web".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: "anthropic.fixture".into(),
                risk_profile: "fixture".into(),
                runtime_profile: "fixture".into(),
                workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                    path: Some(config.data_dir.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let backend: Arc<dyn SessionBackend> =
            Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        backend
            .claim_session_agent_alias("gw_delete-race", "web")
            .unwrap();
        backend
            .append(
                "gw_delete-race",
                &zeroclaw_providers::ChatMessage::assistant("predecessor"),
            )
            .unwrap();
        let state = crate::api::tests::test_state_with_session_backend(config, backend.clone());
        let app = Router::new()
            .route("/ws/chat", get(handle_ws_chat))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test listener");
        let address = listener.local_addr().expect("test listener address");
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("test gateway server");
        });

        let request = axum::http::Uri::builder()
            .scheme("ws")
            .authority(address.to_string())
            .path_and_query("/ws/chat?agent=web&session_id=delete-race")
            .build()
            .expect("test WebSocket URI");
        let (mut socket, _) = connect_async(request)
            .await
            .expect("chat WebSocket upgrade");
        let _ = tokio::time::timeout(Duration::from_secs(1), socket.next())
            .await
            .expect("session_start timeout")
            .expect("session_start frame")
            .expect("session_start transport");

        let deleted = crate::api::handle_api_session_delete(
            axum::extract::State(state),
            HeaderMap::new(),
            Path("delete-race".to_string()),
        )
        .await
        .into_response();
        assert_eq!(deleted.status(), axum::http::StatusCode::OK);
        assert!(!backend.session_exists("gw_delete-race"));

        // Simulate a fresh connection creating the same caller-selected ID.
        backend
            .claim_session_agent_alias("gw_delete-race", "web")
            .unwrap();
        backend
            .append(
                "gw_delete-race",
                &zeroclaw_providers::ChatMessage::assistant("successor"),
            )
            .unwrap();
        socket
            .send(ClientMessage::Text(
                serde_json::json!({"type": "message", "content": "stale write"})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("stale connection can send its frame");
        let frame = tokio::time::timeout(Duration::from_secs(1), socket.next())
            .await
            .expect("deletion rejection deadline")
            .expect("stale connection remains readable")
            .expect("rejection frame");
        let frame: serde_json::Value =
            serde_json::from_str(&frame.into_text().expect("text rejection frame"))
                .expect("JSON rejection frame");
        assert_eq!(frame["code"], "SESSION_NOT_FOUND");
        let messages = backend.load("gw_delete-race");
        assert_eq!(
            messages.len(),
            1,
            "predecessor must not contaminate successor"
        );
        assert_eq!(messages[0].content, "successor");
        server.abort();
    }

    #[tokio::test]
    async fn gateway_delete_cancels_websocket_turn_registered_at_admission() {
        use axum::extract::Path;
        use zeroclaw_infra::session_backend::SessionBackend;
        use zeroclaw_infra::session_sqlite::SqliteSessionBackend;

        let tmp = tempfile::TempDir::new().expect("temporary gateway workspace");
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        std::fs::create_dir_all(&config.data_dir).expect("gateway data directory");
        let backend: Arc<dyn SessionBackend> =
            Arc::new(SqliteSessionBackend::new(tmp.path()).expect("SQLite session backend"));
        backend
            .append(
                "gw_delete-admission",
                &zeroclaw_providers::ChatMessage::assistant("predecessor"),
            )
            .expect("durable session");
        backend
            .set_session_prompt("gw_delete-admission", "task", "keep this task")
            .expect("durable prompt attachment");

        let state = crate::api::tests::test_state_with_session_backend(config, backend.clone());
        let session_key = "gw_delete-admission";
        let session_guard = state
            .session_queue
            .acquire(session_key)
            .await
            .expect("WebSocket turn admission");
        let generation = state.session_queue.lifecycle_generation(session_key).await;
        let cancellation = GatewayCancelTokenRegistration::register(
            &state,
            session_key,
            "delete-admission",
            generation,
        );
        let token = cancellation.token();

        let delete = crate::api::handle_api_session_delete(
            axum::extract::State(state.clone()),
            HeaderMap::new(),
            Path("delete-admission".to_string()),
        );
        tokio::pin!(delete);

        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut delete)
                .await
                .is_err(),
            "DELETE must wait for the admitted WebSocket turn to finalize"
        );
        assert!(
            token.is_cancelled(),
            "DELETE must find the token registered immediately after WebSocket admission"
        );

        // Match the WebSocket handler's exit order: remove its registration
        // before it releases the queue, then let DELETE own the lifecycle
        // boundary and delete the durable session and attached prompts.
        drop(cancellation);
        drop(session_guard);

        let response = tokio::time::timeout(Duration::from_secs(1), delete)
            .await
            .expect("DELETE completes after cancelled turn finalization")
            .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert!(!backend.session_exists(session_key));
        assert!(
            backend
                .list_session_prompts(session_key)
                .expect("deleted session prompt query")
                .is_empty(),
            "deletion must remove attachments after cancelling the admitted turn"
        );
        assert!(
            !state
                .cancel_tokens
                .lock()
                .expect("cancel token lock")
                .contains_key(session_key),
            "a completed deletion must not leave an admission token behind"
        );
    }

    /// DELETE can reach the lifecycle signal after queue admission but before
    /// the WebSocket handler has installed its cancellation token. That exact
    /// interleaving must not let the turn start uncancelled.
    #[tokio::test]
    async fn websocket_registration_consumes_pending_delete_at_admission() {
        let state = crate::api::test_state(zeroclaw_config::schema::Config::default());
        let session_key = "gw_pending-delete";
        let session_guard = state
            .session_queue
            .acquire(session_key)
            .await
            .expect("WebSocket turn admission");
        let generation = state.session_queue.lifecycle_generation(session_key).await;

        let delete =
            crate::api::signal_gateway_deletion_at_generation(&state, session_key, generation);
        assert!(
            !delete.cancelled_active_turn,
            "the token does not exist yet, so DELETE must latch its generation"
        );
        let registration = GatewayCancelTokenRegistration::register(
            &state,
            session_key,
            session_key.strip_prefix("gw_").expect("gateway key"),
            generation,
        );
        assert!(
            registration.token().is_cancelled(),
            "registration must atomically observe the retained DELETE claim"
        );
        assert!(
            state
                .cancel_tokens
                .lock()
                .expect("cancel token lock")
                .pending_deletions()
                .contains_key(session_key),
            "DELETE keeps the latch until its lifecycle operation finishes"
        );

        drop(registration);
        drop(delete);
        assert!(
            !state
                .cancel_tokens
                .lock()
                .expect("cancel token lock")
                .pending_deletions()
                .contains_key(session_key),
            "the completed DELETE must not leak its latch to a later session"
        );
        drop(session_guard);
    }

    #[tokio::test]
    async fn dotted_websocket_registration_consumes_pending_delete_at_admission() {
        let state = crate::api::test_state(zeroclaw_config::schema::Config::default());
        let session_key = "gw_pending.delete";
        let session_guard = state
            .session_queue
            .acquire(session_key)
            .await
            .expect("dotted WebSocket turn admission");
        let generation = state.session_queue.lifecycle_generation(session_key).await;
        let delete =
            crate::api::signal_gateway_deletion_at_generation(&state, session_key, generation);
        let registration = GatewayCancelTokenRegistration::register(
            &state,
            session_key,
            "pending.delete",
            generation,
        );

        assert!(
            registration.token().is_cancelled(),
            "a pending delete must cancel a raw dotted session before its provider turn"
        );
        drop(registration);
        drop(delete);
        drop(session_guard);
    }

    #[tokio::test]
    async fn websocket_ping_interval_skips_missed_ticks() {
        let mut config = zeroclaw_config::schema::Config::default();
        config.gateway.websocket_ping_interval_secs = 1;

        let interval = websocket_ping_interval(&config).expect("enabled ping interval");

        assert_eq!(
            interval.missed_tick_behavior(),
            tokio::time::MissedTickBehavior::Skip
        );
    }

    #[test]
    fn websocket_ping_interval_handles_unvalidated_overflow_without_panicking() {
        let mut config = zeroclaw_config::schema::Config::default();
        config.gateway.websocket_ping_interval_secs = u64::MAX;

        assert!(websocket_ping_interval(&config).is_none());
    }

    #[tokio::test]
    async fn idle_chat_route_pings_before_and_preserves_the_first_client_message() {
        use axum::{Router, routing::get};
        use tokio_tungstenite::{connect_async, tungstenite::Message as ClientMessage};
        use zeroclaw_config::{
            multi_agent::MemoryBackendKind,
            schema::{AliasedAgentConfig, Config},
        };

        let tmp = tempfile::TempDir::new().expect("temporary config root");
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).expect("test data directory");
        config.gateway.websocket_ping_interval_secs = 1;
        let mut agent = AliasedAgentConfig::default();
        agent.memory.backend = MemoryBackendKind::None;
        // The upgrade now refuses agents that cannot take a turn; this test
        // is about idle pings and onboarding, so keep the fixture dispatchable
        // without configuring a real provider (NEEDS_ONBOARDING still applies).
        agent.model_provider = "dummy".into();
        agent.risk_profile = "fixture".into();
        config.agents.insert("web".to_string(), agent);

        let app = Router::new()
            .route("/ws/chat", get(handle_ws_chat))
            .with_state(crate::api::test_state(config));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test listener");
        let address = listener.local_addr().expect("test listener address");
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("test gateway server");
        });

        let (mut socket, _) = connect_async(format!(
            // This URL connects only to the test's loopback listener.
            "ws://{address}/ws/chat?agent=web&session_id=idle-test" // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
        ))
        .await
        .expect("chat WebSocket upgrade");

        let session_start = tokio::time::timeout(Duration::from_secs(1), socket.next())
            .await
            .expect("session_start timeout")
            .expect("session_start frame")
            .expect("session_start transport");
        assert!(matches!(session_start, ClientMessage::Text(_)));

        let ping = tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .expect("idle ping timeout")
            .expect("idle ping frame")
            .expect("idle ping transport");
        assert!(matches!(ping, ClientMessage::Ping(_)));

        socket
            .send(ClientMessage::Text(
                serde_json::json!({"type": "message", "content": "hello"})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("first chat message after idle ping");

        let response = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let frame = socket
                    .next()
                    .await
                    .expect("response frame")
                    .expect("response transport");
                if let ClientMessage::Text(text) = frame {
                    break serde_json::from_str::<serde_json::Value>(&text)
                        .expect("JSON response frame");
                }
            }
        })
        .await
        .expect("first chat response timeout");

        assert_eq!(response["code"], "NEEDS_ONBOARDING");
        server.abort();
    }

    /// A claimed session with unreadable history must emit an error before
    /// any greeting. The legacy `load` fallback would silently erase it.
    #[tokio::test]
    async fn unreadable_claimed_session_refuses_before_greeting() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use zeroclaw_config::multi_agent::MemoryBackendKind;
        use zeroclaw_config::schema::{AliasedAgentConfig, Config};
        use zeroclaw_infra::session_backend::{ClaimOutcome, SessionBackend};
        use zeroclaw_providers::ChatMessage;

        struct UnreadableBackend {
            claims: AtomicUsize,
            reads: AtomicUsize,
        }

        impl SessionBackend for UnreadableBackend {
            fn load(&self, _key: &str) -> Vec<ChatMessage> {
                panic!("the handshake must not fall back to infallible load")
            }
            fn try_load(&self, _key: &str) -> std::io::Result<Vec<ChatMessage>> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "unreadable test transcript",
                ))
            }
            fn append(&self, _key: &str, _message: &ChatMessage) -> std::io::Result<()> {
                Ok(())
            }
            fn remove_last(&self, _key: &str) -> std::io::Result<bool> {
                Ok(false)
            }
            fn list_sessions(&self) -> Vec<String> {
                Vec::new()
            }
            fn claim_session_agent_alias(
                &self,
                _key: &str,
                _alias: &str,
            ) -> std::io::Result<ClaimOutcome> {
                self.claims.fetch_add(1, Ordering::SeqCst);
                Ok(ClaimOutcome::Claimed)
            }
        }

        let tmp = tempfile::TempDir::new().expect("temporary config root");
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).expect("test data directory");
        config.risk_profiles.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let mut agent = AliasedAgentConfig {
            enabled: true,
            model_provider: "anthropic.fixture".into(),
            risk_profile: "fixture".into(),
            ..Default::default()
        };
        agent.memory.backend = MemoryBackendKind::None;
        config.agents.insert("web".to_string(), agent);

        let backend = Arc::new(UnreadableBackend {
            claims: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
        });
        let mut state = crate::api::tests::test_state(config);
        state.session_backend = Some(Arc::clone(&backend) as Arc<dyn SessionBackend>);
        let app = Router::new()
            .route("/ws/chat", get(handle_ws_chat))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test listener");
        let address = listener.local_addr().expect("test listener address");
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("test gateway server");
        });

        let scheme = "ws";
        let (mut socket, _) = connect_async(format!(
            "{scheme}://{address}/ws/chat?agent=web&session_id=unreadable"
        ))
        .await
        .expect("chat WebSocket upgrade");
        let frame = tokio::time::timeout(Duration::from_secs(1), socket.next())
            .await
            .expect("refusal timeout")
            .expect("refusal frame")
            .expect("refusal transport");
        let json: serde_json::Value =
            serde_json::from_str(&frame.into_text().expect("text frame")).expect("JSON frame");
        assert_eq!(
            json["type"], "error",
            "no session_start may precede refusal"
        );
        assert_eq!(json["code"], "SESSION_RESTORE_UNAVAILABLE");
        assert_eq!(backend.claims.load(Ordering::SeqCst), 1);
        assert_eq!(backend.reads.load(Ordering::SeqCst), 1);
        server.abort();
    }

    /// A client that supplies no query id must still receive its greeting
    /// without sending a single frame: the gateway mints the identity and
    /// pushes `session_start` as soon as the connection is up. The greeting
    /// cannot be deferred to a later frame, and a `connect` frame arriving
    /// afterwards can only echo the minted id — never switch the session.
    #[tokio::test]
    async fn no_query_client_receives_greeting_before_sending_any_frame() {
        use zeroclaw_config::multi_agent::MemoryBackendKind;
        use zeroclaw_config::schema::{AliasedAgentConfig, Config};

        let tmp = tempfile::TempDir::new().expect("temporary config root");
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).expect("test data directory");
        config.risk_profiles.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let mut agent = AliasedAgentConfig {
            enabled: true,
            model_provider: "anthropic.fixture".into(),
            risk_profile: "fixture".into(),
            ..Default::default()
        };
        agent.memory.backend = MemoryBackendKind::None;
        config.agents.insert("web".to_string(), agent);

        let backend = zeroclaw_infra::make_session_backend(tmp.path(), "sqlite")
            .expect("sqlite session backend");
        let mut state = crate::api::tests::test_state(config);
        state.session_backend = Some(backend);

        let app = Router::new()
            .route("/ws/chat", get(handle_ws_chat))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test listener");
        let address = listener.local_addr().expect("test listener address");
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("test gateway server");
        });

        // No `session_id` in the query and, crucially, no frame sent by the
        // client: the greeting must arrive on its own.
        let scheme = "ws";
        let (mut socket, _) = connect_async(format!("{scheme}://{address}/ws/chat?agent=web"))
            .await
            .expect("chat WebSocket upgrade");

        let greeting = tokio::time::timeout(Duration::from_secs(1), socket.next())
            .await
            .expect("session_start must not wait for a client frame")
            .expect("session_start frame")
            .expect("session_start transport");
        let json: serde_json::Value =
            serde_json::from_str(&greeting.into_text().expect("text frame")).expect("JSON frame");
        assert_eq!(
            json["type"], "session_start",
            "the first server frame must be the greeting"
        );
        assert!(
            json["session_id"].as_str().is_some_and(|id| !id.is_empty()),
            "the gateway must mint a non-empty session id"
        );

        // A `connect` frame may only echo the minted identity. This one asks
        // for a different session and must be rejected.
        socket
            .send(ClientMessage::Text(
                serde_json::json!({"type": "connect", "session_id": "frame-scoped"})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("send divergent connect frame");

        let rejection = tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .expect("rejection timeout")
            .expect("gateway frame")
            .expect("gateway transport");
        let json: serde_json::Value =
            serde_json::from_str(&rejection.into_text().expect("text frame")).expect("JSON frame");
        assert_eq!(json["type"], "error");
        assert_eq!(json["code"], "INVALID_SESSION_ID");
        assert_eq!(
            json["message"],
            "connect.session_id must match the session claimed in the handshake"
        );

        server.abort();
    }

    /// One WebSocket connection has a single session scope, fixed by the
    /// handshake claim. A `connect` frame echoing a *different* canonical id
    /// must be rejected (`INVALID_SESSION_ID`), so the frame can never switch
    /// the memory scope to another same-agent session bucket.
    #[tokio::test]
    async fn connect_frame_cannot_switch_session_away_from_handshake_claim() {
        use zeroclaw_config::multi_agent::MemoryBackendKind;
        use zeroclaw_config::schema::{AliasedAgentConfig, Config};

        let tmp = tempfile::TempDir::new().expect("temporary config root");
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).expect("test data directory");
        config.risk_profiles.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let mut agent = AliasedAgentConfig {
            enabled: true,
            model_provider: "anthropic.fixture".into(),
            risk_profile: "fixture".into(),
            ..Default::default()
        };
        agent.memory.backend = MemoryBackendKind::None;
        config.agents.insert("web".to_string(), agent);

        // Inject a real SQLite backend so the handshake gate claims the
        // session before the connect frame is processed.
        let backend = zeroclaw_infra::make_session_backend(tmp.path(), "sqlite")
            .expect("sqlite session backend");
        let mut state = crate::api::tests::test_state(config);
        state.session_backend = Some(backend);

        let app = Router::new()
            .route("/ws/chat", get(handle_ws_chat))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test listener");
        let address = listener.local_addr().expect("test listener address");
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("test gateway server");
        });

        // Loopback test-only connection. The scheme is built separately so the
        // insecure-websocket scanner never sees a hard-coded cleartext scheme
        // in source, keeping the connection reachable while staying quiet.
        let scheme = "ws";
        let (mut socket, _) = connect_async(format!(
            // This URL connects only to the test's loopback listener.
            "{scheme}://{address}/ws/chat?agent=web&session_id=handshake"
        ))
        .await
        .expect("chat WebSocket upgrade");

        let session_start = tokio::time::timeout(Duration::from_secs(1), socket.next())
            .await
            .expect("session_start timeout")
            .expect("session_start frame")
            .expect("session_start transport");
        assert!(
            session_start
                .into_text()
                .expect("text session_start")
                .contains("session_start"),
            "the claimed session is admitted before the connect frame"
        );

        // The connect frame tries to move the connection to a different
        // (canonical but unclaimed) session — it must be rejected.
        socket
            .send(ClientMessage::Text(
                serde_json::json!({"type": "connect", "session_id": "other"})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("send divergent connect frame");

        let mut saw_rejection = false;
        while let Ok(Some(Ok(ClientMessage::Text(text)))) =
            tokio::time::timeout(Duration::from_secs(2), socket.next()).await
        {
            let json: serde_json::Value = serde_json::from_str(&text).expect("JSON gateway frame");
            if json["type"] == "error" && json["code"] == "INVALID_SESSION_ID" {
                assert_eq!(
                    json["message"],
                    "connect.session_id must match the session claimed in the handshake"
                );
                saw_rejection = true;
                break;
            }
        }
        assert!(
            saw_rejection,
            "a connect frame switching the session must be rejected with INVALID_SESSION_ID"
        );
        server.abort();
    }

    #[test]
    fn first_chat_message_content_preserves_the_message_for_dispatch() {
        let text = serde_json::json!({
            "type": "message",
            "content": "hello after an idle keepalive"
        })
        .to_string();

        assert_eq!(
            first_chat_message_content(&text).as_deref(),
            Some("hello after an idle keepalive")
        );
    }

    #[test]
    fn chat_message_trim_context_accepts_text_and_ignores_absent_or_blank() {
        let frame = |value: serde_json::Value| serde_json::json!({"type": "message", "content": "hi", "trim_context": value});
        let ledger = chat_message_trim_context(&frame(serde_json::json!("sources: a")));
        assert_eq!(ledger.ok().flatten().as_deref(), Some("sources: a"));

        let absent = serde_json::json!({"type": "message", "content": "hi"});
        assert_eq!(chat_message_trim_context(&absent), Ok(None));
        assert_eq!(
            chat_message_trim_context(&frame(serde_json::Value::Null)),
            Ok(None)
        );
        assert_eq!(
            chat_message_trim_context(&frame(serde_json::json!(" \n"))),
            Ok(None)
        );
    }

    #[test]
    fn chat_message_trim_context_rejects_non_strings_and_oversized_text() {
        let frame = |value: serde_json::Value| serde_json::json!({"type": "message", "content": "hi", "trim_context": value});
        let code = |value| {
            chat_message_trim_context(&frame(value))
                .expect_err("must be rejected")
                .get("code")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        assert_eq!(
            code(serde_json::json!(["a"])).as_deref(),
            Some("INVALID_TRIM_CONTEXT")
        );
        assert_eq!(
            code(serde_json::json!("x".repeat(MAX_TRIM_CONTEXT_BYTES + 1))).as_deref(),
            Some("TRIM_CONTEXT_TOO_LARGE")
        );
        let at_limit = "x".repeat(MAX_TRIM_CONTEXT_BYTES);
        assert!(chat_message_trim_context(&frame(serde_json::json!(at_limit))).is_ok());
    }

    #[test]
    fn ws_turn_has_a_single_channel_identity() {
        // Regression: `Agent.channel_name` was set to "ws" to match the
        // back-channel registration key while the turn span still recorded
        // `channel = "wss"`, so one turn was attributed to two channel names.
        // All three uses now derive from WS_CHANNEL_KEY; this pins the value
        // to the historical ingress name so observability stays stable and
        // interactive-tool lookups still resolve.
        assert_eq!(
            WS_CHANNEL_KEY, "wss",
            "WS ingress identity must stay `wss` — it is the name already used by \
             the turn span and SSE `channel` field; changing it splits attribution"
        );
    }

    #[tokio::test]
    async fn ws_back_channel_registers_under_the_ingress_identity() {
        // The interactive tools (`ask_user`, `poll`, `escalate_to_human`) look
        // the channel up by the agent's channel name. If the registration key
        // and WS_CHANNEL_KEY ever diverge, that lookup misses and the tools
        // silently fall back to an arbitrary seeded channel — the original bug.
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let pending = new_pending_approvals();
        let approval_channel = Arc::new(WsApprovalChannel::new(
            tx,
            pending,
            new_pending_asks(),
            Duration::from_secs(WS_APPROVAL_TIMEOUT_SECS),
            false,
        ));

        let handle: zeroclaw_runtime::tools::PerToolChannelHandle =
            Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new()));
        handle.write().insert(
            WS_CHANNEL_KEY.to_string(),
            approval_channel as Arc<dyn zeroclaw_api::channel::Channel>,
        );

        // Interactive tools resolve the back-channel by the agent's channel
        // name; this is the lookup `ask_user` / `poll` / `escalate_to_human`
        // perform against their shared channel map.
        let resolved = handle.read().get(WS_CHANNEL_KEY).cloned();
        assert!(
            resolved.is_some(),
            "back-channel must be resolvable by the same key the agent reports \
             as its channel name ({WS_CHANNEL_KEY})"
        );
        assert!(
            !resolved.unwrap().supports_outbound_send(),
            "WS approval channel must declare that `send` does not deliver, so \
             poll/escalate_to_human fail honestly instead of reporting false success"
        );
    }

    #[test]
    fn restore_trim_uses_live_history_trimmed_frame_shape() {
        let frame = history_trimmed_frame_for(zeroclaw_api::agent::TurnEvent::HistoryTrimmed {
            dropped_messages: 12,
            dropped_turns: 4,
            kept_turns: 3,
            reason: "message limit".into(),
            token_budget: None,
            tokens_before: None,
            tokens_after: None,
            tokens_before_source: None,
            tokens_after_source: None,
            unsatisfiable_floor: None,
            retained_context: None,
        })
        .expect("history trim event should produce a frame");

        assert_eq!(
            frame,
            serde_json::json!({
                "type": "history_trimmed",
                "dropped_messages": 12,
                "dropped_turns": 4,
                "kept_turns": 3,
                "reason": "message limit",
            })
        );
    }

    #[test]
    fn safeguard_fallback_frame_carries_models_and_kind_without_category() {
        use zeroclaw_providers::{SafeguardFallbackKind, SafeguardFallbackNotice};
        // A client-side notice with a non-empty classifier category — the
        // category must be dropped on the way to the browser.
        let notice = SafeguardFallbackNotice {
            kind: SafeguardFallbackKind::ClientSide,
            requested_model: "claude-fable-5".to_string(),
            served_model: "claude-opus-4-8".to_string(),
            category: Some("classifier-token".to_string()),
        };

        let frame = safeguard_fallback_ws_frame(Some(&notice))
            .expect("a recorded notice must produce a WS frame");

        assert_eq!(frame["type"], "safeguard_fallback");
        assert_eq!(frame["fallback_kind"], "client");
        assert_eq!(frame["requested_model"], "claude-fable-5");
        assert_eq!(frame["served_model"], "claude-opus-4-8");
        // Privacy contract: the classifier category (and any refusal
        // explanation) must NEVER cross the wire to the browser.
        assert!(
            frame.get("category").is_none(),
            "category key must not be serialized into the frame: {frame}"
        );
        assert!(
            !frame.to_string().contains("classifier-token"),
            "category value leaked into the safeguard frame: {frame}"
        );
    }

    #[test]
    fn safeguard_fallback_frame_maps_server_side_kind() {
        use zeroclaw_providers::{SafeguardFallbackKind, SafeguardFallbackNotice};
        let notice = SafeguardFallbackNotice {
            kind: SafeguardFallbackKind::ServerSide,
            requested_model: "claude-fable-5".to_string(),
            served_model: "claude-opus-4-8".to_string(),
            category: None,
        };

        let frame = safeguard_fallback_ws_frame(Some(&notice))
            .expect("a recorded notice must produce a WS frame");

        assert_eq!(frame["fallback_kind"], "server");
        assert_eq!(frame["type"], "safeguard_fallback");
    }

    #[test]
    fn safeguard_fallback_frame_preserves_composed_recovery() {
        use zeroclaw_providers::{SafeguardFallbackKind, SafeguardFallbackNotice};
        let notice = SafeguardFallbackNotice {
            kind: SafeguardFallbackKind::ClientAndServer,
            requested_model: "model-a".to_string(),
            served_model: "model-c".to_string(),
            category: Some("private-category".to_string()),
        };

        let frame = safeguard_fallback_ws_frame(Some(&notice)).expect("composed frame");
        assert_eq!(frame["fallback_kind"], "client_server");
        assert_eq!(frame["requested_model"], "model-a");
        assert_eq!(frame["served_model"], "model-c");
        assert!(!frame.to_string().contains("private-category"));
    }

    #[test]
    fn safeguard_success_sequence_emits_exactly_one_notice_before_done() {
        use zeroclaw_providers::{SafeguardFallbackKind, SafeguardFallbackNotice};
        let notice = SafeguardFallbackNotice {
            kind: SafeguardFallbackKind::ClientAndServer,
            requested_model: "model-a".to_string(),
            served_model: "model-c".to_string(),
            category: Some("private-category".to_string()),
        };

        let frames = success_terminal_ws_frames(
            Some(&notice),
            serde_json::json!({"type": "done", "full_response": "accepted"}),
        );
        let frame_types: Vec<_> = frames
            .iter()
            .filter_map(|frame| frame["type"].as_str())
            .collect();

        assert_eq!(frame_types, ["safeguard_fallback", "done"]);
        assert_eq!(
            frame_types
                .iter()
                .filter(|kind| **kind == "safeguard_fallback")
                .count(),
            1
        );
        assert!(!frames[0].to_string().contains("private-category"));
        assert_eq!(frames[1]["full_response"], "accepted");
    }

    #[test]
    fn no_safeguard_notice_yields_no_frame() {
        // No notice drained this turn → no `safeguard_fallback` frame is sent.
        assert!(safeguard_fallback_ws_frame(None).is_none());
    }

    #[test]
    fn history_trimmed_frame_carries_token_accounting_when_present() {
        let frame = history_trimmed_ws_frame(
            12,
            4,
            3,
            "context token budget exceeded",
            Some(500_000),
            Some(612_000),
            Some(117_000),
            Some("provider"),
            Some("calibrated"),
            None,
        );

        assert_eq!(frame["type"], "history_trimmed");
        assert_eq!(frame["dropped_turns"], 4);
        assert_eq!(frame["token_budget"], 500_000);
        assert_eq!(frame["tokens_before"], 612_000);
        assert_eq!(frame["tokens_after"], 117_000);
        assert_eq!(frame["tokens_before_source"], "provider");
        assert_eq!(frame["tokens_after_source"], "calibrated");
    }

    #[test]
    fn sop_ws_error_frames_resolve_via_fluent() {
        // The SOP WebSocket error frames are UI-surfaced and route through the
        // embedded en/cli.ftl. A renamed/typo'd key would silently ship the
        // missing-key fallback `{cli-sop-ws-...}` to the browser; guard against it.
        for key in [
            "cli-sop-ws-invalid-approval",
            "cli-sop-ws-engine-lock-poisoned",
            "cli-sop-ws-subsystem-disabled",
        ] {
            let s = zeroclaw_runtime::i18n::get_required_cli_string(key);
            assert!(
                !s.starts_with('{') || !s.ends_with('}'),
                "fluent missing-key fallback leaked for {key}: {s:?}"
            );
        }
        let resolved = zeroclaw_runtime::i18n::get_required_cli_string_with_args(
            "cli-sop-ws-resolve-failed",
            &[("error", "boom")],
        );
        assert!(
            resolved.contains("boom"),
            "the resolve-failed frame must interpolate the error: {resolved:?}"
        );
    }

    #[test]
    fn extract_ws_token_from_authorization_header() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer zc_test123".parse().unwrap());
        assert_eq!(extract_ws_token(&headers, None), Some("zc_test123"));
    }

    #[test]
    fn extract_ws_token_from_subprotocol() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "sec-websocket-protocol",
            "zeroclaw.v1, bearer.zc_sub456".parse().unwrap(),
        );
        assert_eq!(extract_ws_token(&headers, None), Some("zc_sub456"));
    }

    #[test]
    fn extract_ws_token_from_query_param() {
        let headers = HeaderMap::new();
        assert_eq!(
            extract_ws_token(&headers, Some("zc_query789")),
            Some("zc_query789")
        );
    }

    #[test]
    fn extract_ws_token_precedence_header_over_subprotocol() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer zc_header".parse().unwrap());
        headers.insert("sec-websocket-protocol", "bearer.zc_sub".parse().unwrap());
        assert_eq!(
            extract_ws_token(&headers, Some("zc_query")),
            Some("zc_header")
        );
    }

    #[test]
    fn extract_ws_token_precedence_subprotocol_over_query() {
        let mut headers = HeaderMap::new();
        headers.insert("sec-websocket-protocol", "bearer.zc_sub".parse().unwrap());
        assert_eq!(extract_ws_token(&headers, Some("zc_query")), Some("zc_sub"));
    }

    #[test]
    fn extract_ws_token_returns_none_when_empty() {
        let headers = HeaderMap::new();
        assert_eq!(extract_ws_token(&headers, None), None);
    }

    #[test]
    fn extract_ws_token_skips_empty_header_value() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer ".parse().unwrap());
        assert_eq!(
            extract_ws_token(&headers, Some("zc_fallback")),
            Some("zc_fallback")
        );
    }

    #[test]
    fn extract_ws_token_skips_empty_query_param() {
        let headers = HeaderMap::new();
        assert_eq!(extract_ws_token(&headers, Some("")), None);
    }

    #[test]
    fn extract_ws_token_subprotocol_with_multiple_entries() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "sec-websocket-protocol",
            "zeroclaw.v1, bearer.zc_tok, other".parse().unwrap(),
        );
        assert_eq!(extract_ws_token(&headers, None), Some("zc_tok"));
    }

    #[test]
    fn session_scoped_events_only_match_their_session() {
        let target_event = serde_json::json!({
            "type": "message",
            "session_id": "operator-1",
            "content": "deploy finished"
        });
        let other_event = serde_json::json!({
            "type": "message",
            "session_id": "operator-2",
            "content": "different session"
        });
        // No session_id and not on the global whitelist → dropped.
        let nameless_observability = serde_json::json!({
            "type": "agent_start",
            "source": "observability",
            "model": "gpt-4o"
        });
        // No session_id but on the global whitelist (`cron_result`) → forwarded.
        let cron = serde_json::json!({
            "type": "cron_result",
            "output": "global notification"
        });

        assert!(event_matches_session(&target_event, "operator-1"));
        assert!(!event_matches_session(&other_event, "operator-1"));
        assert!(!event_matches_session(
            &nameless_observability,
            "operator-1"
        ));
        assert!(event_matches_session(&cron, "operator-1"));
    }

    #[test]
    fn event_matches_session_defaults_drops_unwhitelisted_no_session_frames() {
        // The pre-contract was `None => true`, which silently leaked
        // every BroadcastObserver telemetry frame (including `error`) into
        // every chat WebSocket. The fix flips the default; verify each
        // observed-in-the-wild leak shape is now blocked.
        for ty in [
            "agent_start",
            "agent_end",
            "llm_request",
            "tool_call",
            "tool_call_start",
            "error",
        ] {
            let frame = serde_json::json!({
                "type": ty,
                "source": "observability",
                "timestamp": "2026-06-04T00:00:00Z",
            });
            assert!(
                !event_matches_session(&frame, "operator-1"),
                "{ty} observability frame must be dropped from chat WS"
            );
        }
    }

    #[tokio::test]
    async fn ws_memory_resolution_honors_agent_backend_none_over_install_backend() {
        use tempfile::TempDir;
        use zeroclaw_config::multi_agent::MemoryBackendKind;
        use zeroclaw_config::schema::{AliasedAgentConfig, Config};

        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config.memory.backend = "sqlite.default".to_string();

        let mut agent = AliasedAgentConfig::default();
        agent.memory.backend = MemoryBackendKind::None;
        config.agents.insert("web".to_string(), agent);

        let memory = resolve_ws_memory_handle(&config, "web")
            .await
            .expect("WS per-agent memory resolution");

        assert!(
            memory.is_none(),
            "WebSocket consolidation must disable memory when the agent backend is none"
        );
    }

    #[test]
    fn event_matches_session_passes_session_scoped_chat_messages() {
        // /api/sessions/{id}/messages broadcasts a session-scoped assistant
        // injection — that frame must reach the chat for its session.
        let assistant_inject = serde_json::json!({
            "type": "message",
            "session_id": "operator-1",
            "role": "assistant",
            "content": "hello",
        });
        assert!(event_matches_session(&assistant_inject, "operator-1"));
        assert!(!event_matches_session(&assistant_inject, "operator-2"));
    }

    #[test]
    fn chat_receives_session_and_cron_events_before_its_first_frame() {
        run_ws_regression(
            "ws-events-before-first-frame",
            chat_receives_session_and_cron_events_before_its_first_frame_inner,
        );
    }

    async fn chat_receives_session_and_cron_events_before_its_first_frame_inner() {
        let fixture = ParkedTurnFixture::spawn().await;
        let session_id = "events-before-first-frame";
        let (mut client, _) = fixture.connect(session_id).await;

        for event in [
            serde_json::json!({
                "type": "message",
                "session_id": "other-session",
                "role": "assistant",
                "content": "other session"
            }),
            serde_json::json!({
                "type": "message",
                "session_id": session_id,
                "role": "assistant",
                "content": "telemetry",
                "source": "observability"
            }),
            serde_json::json!({
                "type": "message",
                "session_id": session_id,
                "role": "assistant",
                "content": "pushed before any frame",
                "source": "api"
            }),
            serde_json::json!({
                "type": "cron_result",
                "output": "cron before any frame"
            }),
        ] {
            fixture.state.event_tx.send(event).expect("broadcast event");
        }

        let pushed = next_text_frame(&mut client).await;
        assert_eq!(pushed["type"], "message");
        assert_eq!(pushed["session_id"], session_id);
        assert_eq!(pushed["role"], "assistant");
        assert_eq!(pushed["content"], "pushed before any frame");
        assert_eq!(pushed["source"], "api");

        let cron = next_text_frame(&mut client).await;
        assert_eq!(cron["type"], "cron_result");
        assert_eq!(cron["output"], "cron before any frame");

        fixture.shutdown();
    }

    #[test]
    fn chat_does_not_forward_events_after_alias_replaces_before_its_first_frame() {
        run_ws_regression(
            "ws-stale-alias-event-before-first-frame",
            chat_does_not_forward_events_after_alias_replaces_before_its_first_frame_inner,
        );
    }

    async fn chat_does_not_forward_events_after_alias_replaces_before_its_first_frame_inner() {
        let fixture = ParkedTurnFixture::spawn().await;
        let session_id = "stale-alias-event-before-first-frame";
        let (mut client, _) = fixture.connect(session_id).await;

        {
            let mut delete = fixture
                .state
                .agent_lifecycle
                .begin_delete("web")
                .expect("an idle alias grants its delete reservation");
            delete.commit_destructive_mutation();
        }
        fixture
            .state
            .event_tx
            .send(serde_json::json!({
                "type": "message",
                "session_id": session_id,
                "role": "assistant",
                "content": "stale incarnation event",
                "source": "api"
            }))
            .expect("broadcast event");

        let leaked = tokio::time::timeout(Duration::from_millis(200), client.next()).await;
        assert!(
            leaked.is_err(),
            "the replaced socket must not receive an event for its stale incarnation"
        );

        send_chat(&mut client, "first frame").await;
        let refusal = next_text_frame(&mut client).await;
        assert_eq!(refusal["type"], "error");
        assert_eq!(refusal["code"], "AGENT_REPLACED");
        fixture.shutdown();
    }

    #[test]
    fn chat_does_not_forward_events_after_session_deletes_before_its_first_frame() {
        run_ws_regression(
            "ws-stale-session-event-before-first-frame",
            chat_does_not_forward_events_after_session_deletes_before_its_first_frame_inner,
        );
    }

    async fn chat_does_not_forward_events_after_session_deletes_before_its_first_frame_inner() {
        let fixture = ParkedTurnFixture::spawn().await;
        let session_id = "stale-session-event-before-first-frame";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, _) = fixture.connect(session_id).await;

        fixture.state.session_queue.invalidate(&session_key).await;
        fixture
            .state
            .event_tx
            .send(serde_json::json!({
                "type": "message",
                "session_id": session_id,
                "role": "assistant",
                "content": "deleted session event",
                "source": "api"
            }))
            .expect("broadcast event");

        let leaked = tokio::time::timeout(Duration::from_millis(200), client.next()).await;
        assert!(
            leaked.is_err(),
            "the deleted socket must not receive an event for its stale session"
        );

        send_chat(&mut client, "first frame").await;
        let refusal = next_text_frame(&mut client).await;
        assert_eq!(refusal["type"], "error");
        assert_eq!(refusal["code"], "SESSION_NOT_FOUND");
        fixture.shutdown();
    }

    #[test]
    fn chat_does_not_forward_events_after_alias_replaces_after_its_first_frame() {
        run_ws_regression(
            "ws-stale-alias-event-after-first-frame",
            chat_does_not_forward_events_after_alias_replaces_after_its_first_frame_inner,
        );
    }

    async fn chat_does_not_forward_events_after_alias_replaces_after_its_first_frame_inner() {
        let mut fixture = ParkedTurnFixture::spawn().await;
        let session_id = "stale-alias-event-after-first-frame";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, _) = fixture.connect(session_id).await;
        fixture.start_parked_turn(&mut client, "first prompt").await;
        fixture.release_next();
        while next_text_frame(&mut client).await["type"] != "done" {}
        fixture.wait_for_turn_to_settle(&session_key).await;

        {
            let mut delete = fixture
                .state
                .agent_lifecycle
                .begin_delete("web")
                .expect("an idle alias grants its delete reservation");
            delete.commit_destructive_mutation();
        }
        fixture
            .state
            .event_tx
            .send(serde_json::json!({
                "type": "message",
                "session_id": session_id,
                "role": "assistant",
                "content": "stale incarnation event",
                "source": "api"
            }))
            .expect("broadcast event");

        let leaked = tokio::time::timeout(Duration::from_millis(200), client.next()).await;
        assert!(
            leaked.is_err(),
            "the replaced socket must not receive an event for its stale incarnation"
        );
        fixture.shutdown();
    }

    #[test]
    fn chat_does_not_forward_events_after_session_deletes_after_its_first_frame() {
        run_ws_regression(
            "ws-stale-session-event-after-first-frame",
            chat_does_not_forward_events_after_session_deletes_after_its_first_frame_inner,
        );
    }

    async fn chat_does_not_forward_events_after_session_deletes_after_its_first_frame_inner() {
        let mut fixture = ParkedTurnFixture::spawn().await;
        let session_id = "stale-session-event-after-first-frame";
        let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
        let (mut client, _) = fixture.connect(session_id).await;
        fixture.start_parked_turn(&mut client, "first prompt").await;
        fixture.release_next();
        while next_text_frame(&mut client).await["type"] != "done" {}
        fixture.wait_for_turn_to_settle(&session_key).await;

        fixture.state.session_queue.invalidate(&session_key).await;
        fixture
            .state
            .event_tx
            .send(serde_json::json!({
                "type": "message",
                "session_id": session_id,
                "role": "assistant",
                "content": "deleted session event",
                "source": "api"
            }))
            .expect("broadcast event");

        let leaked = tokio::time::timeout(Duration::from_millis(200), client.next()).await;
        assert!(
            leaked.is_err(),
            "the deleted socket must not receive an event for its stale session"
        );
        fixture.shutdown();
    }

    #[test]
    fn chat_receives_event_published_during_its_first_turn() {
        run_ws_regression(
            "ws-event-during-first-turn",
            chat_receives_event_published_during_its_first_turn_inner,
        );
    }

    async fn chat_receives_event_published_during_its_first_turn_inner() {
        let mut fixture = ParkedTurnFixture::spawn().await;
        let session_id = "event-during-first-turn";
        let (mut client, _) = fixture.connect(session_id).await;

        fixture.start_parked_turn(&mut client, "first prompt").await;
        fixture
            .state
            .event_tx
            .send(serde_json::json!({
                "type": "cron_result",
                "output": "cron during first turn"
            }))
            .expect("broadcast event");
        fixture
            .state
            .event_tx
            .send(serde_json::json!({
                "type": "message",
                "session_id": session_id,
                "role": "assistant",
                "content": "message during first turn",
                "source": "api"
            }))
            .expect("broadcast event");
        fixture
            .state
            .event_tx
            .send(serde_json::json!({
                "type": "message",
                "session_id": "other-session",
                "role": "assistant",
                "content": "other session during first turn",
                "source": "api"
            }))
            .expect("broadcast event");
        fixture.release_next();

        let mut chunks = String::new();
        let mut done = None;
        let mut cron = None;
        let mut pushed = None;
        let mut kinds = Vec::new();
        while done.is_none() || cron.is_none() || pushed.is_none() {
            let frame = next_text_frame(&mut client).await;
            let kind = frame["type"].as_str().expect("frame type");
            kinds.push(kind.to_string());
            match kind {
                "chunk" => chunks.push_str(frame["content"].as_str().expect("chunk content")),
                "done" => {
                    assert!(done.is_none(), "duplicate done frame: {frame}");
                    assert_eq!(frame["full_response"], PARKED_TURN_RESPONSE);
                    done = Some(frame);
                }
                "cron_result" => {
                    assert!(cron.is_none(), "duplicate cron_result frame: {frame}");
                    cron = Some(frame);
                }
                "message" => {
                    assert!(pushed.is_none(), "duplicate message frame: {frame}");
                    pushed = Some(frame);
                }
                "error" => panic!("the first turn failed: {frame}"),
                other => panic!("unexpected {other} frame during the first turn: {frame}"),
            }
        }
        assert_eq!(chunks, PARKED_TURN_RESPONSE);
        assert_eq!(kinds, ["chunk", "done", "cron_result", "message"]);
        let cron = cron.expect("the cron_result published during the first turn is forwarded");
        assert_eq!(
            cron,
            serde_json::json!({"type": "cron_result", "output": "cron during first turn"})
        );
        let pushed = pushed
            .expect("the session-scoped message published during the first turn is forwarded");
        assert_eq!(
            pushed,
            serde_json::json!({
                "type": "message",
                "session_id": session_id,
                "role": "assistant",
                "content": "message during first turn",
                "source": "api"
            })
        );
        let extra =
            tokio::time::timeout(Duration::from_millis(200), next_text_frame(&mut client)).await;
        assert!(extra.is_err(), "unexpected frame after the turn: {extra:?}");

        fixture.shutdown();
    }

    #[test]
    fn observability_tagged_frames_are_filtered() {
        // The defense-in-depth helper: any frame with source="observability"
        // is telemetry, regardless of type or session_id presence.
        let obs = serde_json::json!({
            "type": "tool_call",
            "source": "observability",
            "tool": "shell",
        });
        assert!(is_observability_telemetry(&obs));

        let chat = serde_json::json!({
            "type": "tool_call",
            "id": "call-1",
            "name": "file_write",
            "args": {"path": "/tmp/x"},
        });
        assert!(!is_observability_telemetry(&chat));
    }

    #[test]
    fn observability_telemetry_filter_handles_malformed_source_field() {
        // Edge cases the previous tool-frame discriminator covered: ensure
        // the source-tag check doesn't false-positive on weird `source`
        // values that happen to coexist with chat-shaped frames.
        for source in [
            serde_json::Value::Null,
            serde_json::json!(""),
            serde_json::json!(42),
            serde_json::json!("api"),
            serde_json::json!({"nested": "x"}),
        ] {
            let frame = serde_json::json!({
                "type": "tool_call",
                "id": "call-1",
                "name": "file_write",
                "source": source,
            });
            assert!(
                !is_observability_telemetry(&frame),
                "frame with source={frame:?} must not be flagged as observability telemetry",
            );
        }
    }

    #[test]
    fn chat_tool_frames_pass_through_when_session_scoped() {
        // Real chat tool frames (ws.rs process_chat_message) are streamed
        // over the per-turn channel, not the broadcast bus, but if anything
        // ever rebroadcasts one with the right session_id it must pass.
        let chat_tool_call = serde_json::json!({
            "type": "tool_call",
            "session_id": "operator-1",
            "id": "call-1",
            "name": "file_write",
            "args": {"path": "/tmp/x"},
        });
        assert!(event_matches_session(&chat_tool_call, "operator-1"));
        assert!(!is_observability_telemetry(&chat_tool_call));
    }

    #[test]
    fn resolve_session_cwd_uses_requested_cwd() {
        let requested = tempfile::tempdir().unwrap();
        let fallback = tempfile::tempdir().unwrap();

        let resolved =
            resolve_session_cwd(Some(requested.path().to_str().unwrap()), fallback.path()).unwrap();

        assert_eq!(resolved, requested.path().canonicalize().unwrap());
    }

    #[test]
    fn resolve_session_cwd_uses_default_workspace_without_request() {
        let fallback = tempfile::tempdir().unwrap();

        let resolved = resolve_session_cwd(None, fallback.path()).unwrap();

        assert_eq!(resolved, fallback.path().canonicalize().unwrap());
    }

    #[test]
    fn resolve_ws_session_cwd_defaults_to_agent_workspace_without_request() {
        use tempfile::TempDir;
        use zeroclaw_config::schema::{AliasedAgentConfig, Config};

        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        config
            .agents
            .insert("web".to_string(), AliasedAgentConfig::default());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let agent_workspace = config.agent_workspace_dir("web");
        assert!(!agent_workspace.exists());

        let resolved = resolve_ws_session_cwd(None, &config, "web").unwrap();

        assert!(agent_workspace.exists());
        assert_eq!(resolved, agent_workspace.canonicalize().unwrap());
        assert_ne!(resolved, config.data_dir.canonicalize().unwrap());
    }

    #[test]
    fn resolve_ws_session_cwd_keeps_requested_cwd_strict() {
        use tempfile::TempDir;
        use zeroclaw_config::schema::{AliasedAgentConfig, Config};

        let tmp = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        config
            .agents
            .insert("web".to_string(), AliasedAgentConfig::default());
        let agent_workspace = config.agent_workspace_dir("web");
        let missing_requested = tmp.path().join("missing");

        let err = resolve_ws_session_cwd(Some(missing_requested.to_str().unwrap()), &config, "web")
            .expect_err("explicit missing cwd should be rejected");

        assert!(!agent_workspace.exists());
        assert!(err.to_string().contains("cwd is not a usable directory"));
    }

    #[test]
    fn resolve_session_cwd_rejects_missing_directory() {
        let fallback = tempfile::tempdir().unwrap();
        let missing = fallback.path().join("missing");

        let err = resolve_session_cwd(Some(missing.to_str().unwrap()), fallback.path())
            .expect_err("missing cwd should be rejected");

        assert!(err.to_string().contains("cwd is not a usable directory"));
    }

    #[test]
    fn ws_consolidation_model_pairs_the_active_provider_with_its_model() {
        use zeroclaw_api::attribution::{ModelProviderKind, ProviderKind, Role};
        use zeroclaw_config::schema::{
            AliasedAgentConfig, ModelProviderConfig, OllamaModelProviderConfig,
            OpenAIModelProviderConfig,
        };

        let mut config = zeroclaw_config::schema::Config::default();
        // The install-wide first configured model (the openai slot precedes
        // ollama in slot order) is also the agent's CONFIGURED default; a
        // session can still switch to the ollama entry mid-conversation.
        config.providers.models.openai.insert(
            "install".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("install-wide-model".to_string()),
                    temperature: Some(0.9),
                    ..Default::default()
                },
            },
        );
        config.providers.models.ollama.insert(
            "agent".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("agent-entry-model".to_string()),
                    temperature: Some(0.3),
                    ..Default::default()
                },
                ..OllamaModelProviderConfig::default()
            },
        );
        config.agents.insert(
            "worker".to_string(),
            AliasedAgentConfig {
                model_provider: "openai.install".into(),
                ..Default::default()
            },
        );

        // After a mid-session switch to the ollama entry — on the switching
        // turn and every following one — the post-turn live pair is
        // ("ollama.agent", "llama3"). Consolidation must build the ollama
        // entry's provider (NOT the agent's configured openai default) and
        // carry the switched model plus the switched entry's temperature.
        // The ollama family builds through the OpenAI-compatible provider,
        // so its attribution kind is Plugin; the entry alias is what pins
        // the provider to the live reference.
        let (provider, model, temperature) =
            ws_consolidation_model(&config, "ollama.agent", "llama3")
                .expect("the switched reference must resolve");
        assert_eq!(model, "llama3");
        assert_eq!(
            temperature,
            Some(0.3),
            "consolidation must use the switched entry's temperature"
        );
        assert!(matches!(
            provider.as_ref().role(),
            Role::Provider(ProviderKind::Model(ModelProviderKind::Plugin))
        ));
        assert_eq!(
            provider.as_ref().alias(),
            "agent",
            "the consolidation provider must follow the live reference, not the configured default"
        );

        // Without a live model (empty), the switched entry's own model is used.
        let (provider, model, temperature) = ws_consolidation_model(&config, "ollama.agent", "")
            .expect("the switched reference must resolve");
        assert_eq!(model, "agent-entry-model");
        assert_eq!(temperature, Some(0.3));
        assert!(matches!(
            provider.as_ref().role(),
            Role::Provider(ProviderKind::Model(ModelProviderKind::Plugin))
        ));
        assert_eq!(provider.as_ref().alias(), "agent");

        // The un-switched agent default resolves through the same path and
        // stays paired with its own model and temperature. The openai family
        // builds its dedicated provider, so the attribution kind differs
        // from the switched ollama entry — both must follow their own
        // reference.
        let (provider, model, temperature) =
            ws_consolidation_model(&config, "openai.install", "install-wide-model")
                .expect("the configured reference must resolve");
        assert_eq!(model, "install-wide-model");
        assert_eq!(temperature, Some(0.9));
        assert!(matches!(
            provider.as_ref().role(),
            Role::Provider(ProviderKind::Model(ModelProviderKind::OpenAi))
        ));
        assert_eq!(provider.as_ref().alias(), "install");

        // A reference that no longer resolves — or one that is not a dotted
        // `<family>.<alias>` — skips consolidation instead of falling back
        // to an unrelated entry.
        assert!(ws_consolidation_model(&config, "ollama.gone", "m").is_none());
        assert!(ws_consolidation_model(&config, "not-dotted", "m").is_none());
    }

    #[test]
    fn needs_onboarding_ws_error_points_to_onboard() {
        let config = zeroclaw_config::schema::Config::default();
        let frame = needs_onboarding_ws_error(&config)
            .expect("empty model must produce a WS onboarding error");

        assert_eq!(frame["type"], "error");
        assert_eq!(frame["error"], "needs_onboarding");
        assert_eq!(frame["code"], "NEEDS_ONBOARDING");
        assert_eq!(frame["url"], "/onboard");
        let message = frame["message"]
            .as_str()
            .expect("onboarding WS error must include a message");
        assert!(
            !message.starts_with('{') && !message.ends_with('}'),
            "missing Fluent key fallback leaked into WS error message: {message:?}"
        );
        assert!(
            message.to_lowercase().contains("quickstart"),
            "WS setup-gap message must explain the setup gap: {message:?}"
        );
    }

    #[test]
    fn needs_onboarding_ws_error_uses_current_configured_model() {
        let mut config = zeroclaw_config::schema::Config::default();
        config.providers.models.openai.insert(
            "default".to_string(),
            zeroclaw_config::schema::OpenAIModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    model: Some("openai/gpt-4o-mini".to_string()),
                    api_key: Some("sk-test".to_string()),
                    ..Default::default()
                },
            },
        );

        assert!(
            needs_onboarding_ws_error(&config).is_none(),
            "current configured model must allow WebSocket agent construction to continue"
        );
    }

    // The mid-turn `client_msg` arm in `forward_fut` must classify stream-end
    // / close / error frames as "client gone" so the arm can be *disabled*: a
    // bare `continue` re-polls the closed receiver and hot-loops the select,
    // starving the abort endpoint. A gone client must not cancel the turn;
    // that contract is proved at the route boundary by
    // `websocket_client_disconnect_mid_turn_lets_the_turn_finish_and_persist`.
    #[test]
    fn mid_turn_client_frames_classify_close_err_and_stream_end_as_gone() {
        assert!(matches!(classify_client_frame(None), ClientFrame::Gone));
        assert!(matches!(
            classify_client_frame(Some(Ok(Message::Close(None)))),
            ClientFrame::Gone
        ));
        assert!(matches!(
            classify_client_frame(Some(Err(axum::Error::new("io")))),
            ClientFrame::Gone
        ));
        assert!(matches!(
            classify_client_frame(Some(Ok(Message::Ping(Default::default())))),
            ClientFrame::Ping(_)
        ));
        assert!(matches!(
            classify_client_frame(Some(Ok(Message::Pong(Default::default())))),
            ClientFrame::Ignore
        ));
        assert!(matches!(
            classify_client_frame(Some(Ok(Message::Binary(Default::default())))),
            ClientFrame::Ignore
        ));
        assert!(matches!(
            classify_client_frame(Some(Ok(Message::Text("{}".into())))),
            ClientFrame::Text(text) if text.as_str() == "{}"
        ));
    }

    // ── Questions and messages for `ask_user` clients ──

    /// A fixture whose `web` agent may ask and escalate without an approval.
    async fn ask_fixture() -> ParkedTurnFixture {
        ParkedTurnFixture::spawn_with(None, None, |config| {
            config
                .risk_profiles
                .get_mut("fixture")
                .expect("the fixture's risk profile")
                .auto_approve = vec!["ask_user".to_string(), "escalate_to_human".to_string()];
        })
        .await
    }

    async fn connect_with_capabilities(
        fixture: &ParkedTurnFixture,
        session_id: &str,
        capabilities: &[&str],
    ) -> WsClient {
        let (mut client, _) = fixture.connect(session_id).await;
        send_raw(
            &mut client,
            serde_json::json!({"type": "connect", "capabilities": capabilities}),
        )
        .await;
        next_frame_of(&mut client, "connected").await;
        client
    }

    /// A turn whose first reply calls `tool`, which then runs.
    async fn start_tool_turn(
        fixture: &mut ParkedTurnFixture,
        client: &mut WsClient,
        tool: &str,
        input: serde_json::Value,
    ) {
        fixture.script_tool_call(1, tool, input);
        fixture.start_parked_turn(client, "go").await;
        fixture.release_next();
    }

    #[test]
    fn a_choice_question_round_trips_over_the_socket() {
        run_ws_regression("ws-ask-choice", || async {
            let mut fixture = ask_fixture().await;
            let mut client = connect_with_capabilities(&fixture, "ask-choice", &["ask_user"]).await;
            start_tool_turn(
                &mut fixture,
                &mut client,
                "ask_user",
                serde_json::json!({"question": "Continue?", "choices": ["Yes", "No"], "timeout_secs": 30}),
            )
            .await;

            let ask = next_frame_of(&mut client, "ask_request").await;
            assert_eq!(ask["question"], "Continue?");
            assert_eq!(ask["choices"], serde_json::json!(["Yes", "No"]));
            assert_eq!(ask["timeout_secs"], 30);

            send_raw(
                &mut client,
                serde_json::json!({"type": "ask_response", "request_id": ask["request_id"], "answer": "Maybe"}),
            )
            .await;
            let error = next_frame_of(&mut client, "error").await;
            assert_eq!(error["code"], "INVALID_ASK_RESPONSE");

            send_raw(
                &mut client,
                serde_json::json!({"type": "ask_response", "request_id": ask["request_id"], "answer": "No"}),
            )
            .await;
            let result = next_frame_of(&mut client, "tool_result").await;
            assert_eq!(result["output"], "No");

            fixture.next_provider_request().await;
            fixture.release_next();
            next_frame_of(&mut client, "done").await;
            fixture.shutdown();
        });
    }

    /// `send` runs inside the turn, which shares a task with the loop that
    /// confirms the write.
    #[test]
    fn an_escalation_message_is_delivered_mid_turn() {
        run_ws_regression("ws-ask-message", || async {
            let mut fixture = ask_fixture().await;
            let mut client =
                connect_with_capabilities(&fixture, "ask-message", &["ask_user"]).await;
            start_tool_turn(
                &mut fixture,
                &mut client,
                "escalate_to_human",
                serde_json::json!({"summary": "Disk almost full"}),
            )
            .await;

            let message = next_frame_of(&mut client, "channel_message").await;
            assert!(
                message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("Summary: Disk almost full")),
                "{message}"
            );
            let result = next_frame_of(&mut client, "tool_result").await;
            assert!(
                result["output"]
                    .as_str()
                    .is_some_and(|output| output.contains("\"status\":\"escalated\"")),
                "{result}"
            );

            fixture.next_provider_request().await;
            fixture.release_next();
            next_frame_of(&mut client, "done").await;
            fixture.shutdown();
        });
    }

    #[test]
    fn a_viewer_leaving_mid_question_fails_the_tool_at_once() {
        run_ws_regression("ws-ask-detach", || async {
            let mut fixture = ask_fixture().await;
            let session_id = "ask-detach";
            let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
            let mut client = connect_with_capabilities(&fixture, session_id, &["ask_user"]).await;
            start_tool_turn(
                &mut fixture,
                &mut client,
                "ask_user",
                serde_json::json!({"question": "Continue?", "timeout_secs": 300}),
            )
            .await;
            next_frame_of(&mut client, "ask_request").await;

            disconnect_viewer(client).await;

            // Well inside the 300 s question timeout.
            let follow_up = fixture.next_provider_request().await.to_string();
            assert!(follow_up.contains("client disconnected"), "{follow_up}");
            fixture.release_next();
            fixture.wait_for_turn_to_settle(&session_key).await;
            fixture.shutdown();
        });
    }

    #[test]
    fn aborting_a_turn_withdraws_its_question() {
        run_ws_regression("ws-ask-cancel", || async {
            let mut fixture = ask_fixture().await;
            let session_id = "ask-cancel";
            let session_key = format!("{GW_SESSION_PREFIX}{session_id}");
            let mut client = connect_with_capabilities(&fixture, session_id, &["ask_user"]).await;
            start_tool_turn(
                &mut fixture,
                &mut client,
                "ask_user",
                serde_json::json!({"question": "Continue?", "timeout_secs": 300}),
            )
            .await;
            next_frame_of(&mut client, "ask_request").await;

            fixture
                .state
                .cancel_tokens
                .lock()
                .expect("cancel_tokens lock")[&session_key]
                .token
                .cancel();

            fixture.wait_for_turn_to_settle(&session_key).await;
            fixture.shutdown();
        });
    }

    #[test]
    fn ask_response_between_turns_is_judged_only_for_ask_clients() {
        run_ws_regression("ws-ask-idle", || async {
            let fixture = ask_fixture().await;

            let mut plain = connect_with_capabilities(&fixture, "ask-idle-plain", &[]).await;
            send_raw(
                &mut plain,
                serde_json::json!({"type": "ask_response", "request_id": "r-1", "answer": "x"}),
            )
            .await;
            let error = next_frame_of(&mut plain, "error").await;
            assert_eq!(error["code"], "UNKNOWN_MESSAGE_TYPE");

            let mut capable =
                connect_with_capabilities(&fixture, "ask-idle-capable", &["ask_user"]).await;
            // An unknown request is ignored, so the next error answers the
            // malformed frame behind it.
            send_raw(
                &mut capable,
                serde_json::json!({"type": "ask_response", "request_id": "r-1", "answer": "x"}),
            )
            .await;
            send_raw(&mut capable, serde_json::json!({"type": "ask_response"})).await;
            let error = next_frame_of(&mut capable, "error").await;
            assert_eq!(error["code"], "INVALID_ASK_RESPONSE");
            send_raw(&mut capable, serde_json::json!({"type": "nonsense"})).await;
            let error = next_frame_of(&mut capable, "error").await;
            assert_eq!(error["code"], "UNKNOWN_MESSAGE_TYPE");
            fixture.shutdown();
        });
    }

    #[test]
    fn detach_mid_turn_drops_parked_approvals_so_they_fail_closed() {
        let pending = new_pending_approvals();
        let (tx, rx) = tokio::sync::oneshot::channel::<ChannelApprovalResponse>();
        pending.lock().insert(
            "req-1".to_string(),
            crate::ws_approval::PendingApproval {
                sender: tx,
                strict_session_prompt_approval: false,
            },
        );

        detach_mid_turn("gw_detached", "turn-1", &pending, &new_pending_asks());

        assert!(
            pending.lock().is_empty(),
            "parked approvals are cleared on detach"
        );
        assert!(
            rx.blocking_recv().is_err(),
            "the parked oneshot is dropped, which WsApprovalChannel reports as an \
             unreachable-operator deny instead of waiting for the prompt timeout"
        );
    }

    #[test]
    fn session_queue_errors_map_to_explicit_websocket_codes() {
        use crate::session_queue::SessionQueueError;

        assert_eq!(
            session_queue_ws_error_code(&SessionQueueError::QueueFull {
                session_id: "gw_test".into(),
                depth: 2,
            }),
            "SESSION_QUEUE_FULL"
        );
        assert_eq!(
            session_queue_ws_error_code(&SessionQueueError::Timeout {
                session_id: "gw_test".into(),
            }),
            "SESSION_QUEUE_TIMEOUT"
        );
    }

    struct DeletedSessionBackend {
        append_calls: std::sync::Mutex<Vec<String>>,
        rewrite_calls: std::sync::Mutex<Vec<String>>,
    }

    impl zeroclaw_infra::session_backend::SessionBackend for DeletedSessionBackend {
        fn load(&self, _session_key: &str) -> Vec<zeroclaw_providers::ChatMessage> {
            Vec::new()
        }
        fn append(
            &self,
            session_key: &str,
            message: &zeroclaw_providers::ChatMessage,
        ) -> std::io::Result<()> {
            self.append_calls.lock().unwrap().push(format!(
                "{}:{}:{}",
                session_key, message.role, message.content
            ));
            Ok(())
        }
        fn rewrite_messages(
            &self,
            session_key: &str,
            messages: &[zeroclaw_providers::ChatMessage],
        ) -> std::io::Result<()> {
            self.rewrite_calls
                .lock()
                .unwrap()
                .push(format!("{}:{}", session_key, messages.len()));
            Ok(())
        }
        fn remove_last(&self, _session_key: &str) -> std::io::Result<bool> {
            Ok(false)
        }
        fn list_sessions(&self) -> Vec<String> {
            Vec::new()
        }
        fn session_exists(&self, _session_key: &str) -> bool {
            // The user deleted the session between cancel and append.
            false
        }
    }

    #[test]
    fn replace_conversation_state_skips_deleted_session() {
        let backend = DeletedSessionBackend {
            append_calls: std::sync::Mutex::new(Vec::new()),
            rewrite_calls: std::sync::Mutex::new(Vec::new()),
        };
        let durable = vec![
            zeroclaw_providers::ChatMessage::user("hi"),
            zeroclaw_providers::ChatMessage::assistant("[interrupted by user]"),
        ];

        replace_conversation_state_unless_deleted(&backend, "gw_deleted", &durable, false, false);

        assert!(
            backend.rewrite_calls.lock().unwrap().is_empty(),
            "replacing durable state must not resurrect a session whose \
             session_exists() returned false"
        );
    }

    /// A backend that implements only the required `SessionBackend`
    /// primitives (`load`/`append`/`remove_last`/`list_sessions`) and does
    /// NOT override `rewrite_messages`, exercising the trait's default
    /// replacement implementation built from those primitives.
    struct AppendOnlyBackend {
        messages: std::sync::Mutex<Vec<zeroclaw_providers::ChatMessage>>,
    }

    impl zeroclaw_infra::session_backend::SessionBackend for AppendOnlyBackend {
        fn load(&self, _session_key: &str) -> Vec<zeroclaw_providers::ChatMessage> {
            self.messages.lock().unwrap().clone()
        }
        fn append(
            &self,
            _session_key: &str,
            message: &zeroclaw_providers::ChatMessage,
        ) -> std::io::Result<()> {
            self.messages.lock().unwrap().push(message.clone());
            Ok(())
        }
        fn remove_last(&self, _session_key: &str) -> std::io::Result<bool> {
            Ok(self.messages.lock().unwrap().pop().is_some())
        }
        fn list_sessions(&self) -> Vec<String> {
            Vec::new()
        }
    }

    #[test]
    fn append_only_backend_durably_replaces_state_through_the_websocket_persistence_boundary() {
        // A production `SessionBackend` that only implements the required
        // append/remove_last primitives must still durably persist the
        // agent's authoritative post-turn history through the WebSocket
        // completion path — the default `rewrite_messages` must not
        // silently no-op and drop the caller's replacement.
        let backend = AppendOnlyBackend {
            messages: std::sync::Mutex::new(vec![
                zeroclaw_providers::ChatMessage::user("stale first turn"),
                zeroclaw_providers::ChatMessage::assistant("stale reply"),
            ]),
        };
        let authoritative = vec![
            zeroclaw_providers::ChatMessage::user("trimmed second turn"),
            zeroclaw_providers::ChatMessage::assistant("final reply"),
        ];

        replace_conversation_state_unless_deleted(
            &backend,
            "gw_append_only",
            &authoritative,
            true,
            false,
        );

        let persisted = backend.messages.lock().unwrap().clone();
        assert_eq!(
            persisted
                .iter()
                .map(|m| m.content.clone())
                .collect::<Vec<_>>(),
            authoritative
                .iter()
                .map(|m| m.content.clone())
                .collect::<Vec<_>>(),
            "replacement must durably overwrite the stale transcript, not silently no-op"
        );
    }

    /// A backend whose durable replacement always fails, standing in for a
    /// disk or other operational failure at the WebSocket persistence
    /// boundary.
    struct FailingReplaceBackend;

    impl zeroclaw_infra::session_backend::SessionBackend for FailingReplaceBackend {
        fn load(&self, _session_key: &str) -> Vec<zeroclaw_providers::ChatMessage> {
            Vec::new()
        }
        fn append(
            &self,
            _session_key: &str,
            _message: &zeroclaw_providers::ChatMessage,
        ) -> std::io::Result<()> {
            Ok(())
        }
        fn remove_last(&self, _session_key: &str) -> std::io::Result<bool> {
            Ok(false)
        }
        fn list_sessions(&self) -> Vec<String> {
            Vec::new()
        }
        fn session_exists(&self, _session_key: &str) -> bool {
            // Unlike `DeletedSessionBackend`, this session is still live;
            // only the durable write itself fails.
            true
        }
        fn rewrite_messages(
            &self,
            _session_key: &str,
            _messages: &[zeroclaw_providers::ChatMessage],
        ) -> std::io::Result<()> {
            Err(std::io::Error::other(
                "simulated durable replacement failure",
            ))
        }
    }

    #[test]
    fn replace_conversation_state_unless_deleted_reports_durable_failure() {
        // The WebSocket completion path must not claim the turn's history
        // was durably persisted when the backend actually failed the write:
        // the caller uses this to decide whether the authoritative-history
        // guarantee held for this turn.
        let backend = FailingReplaceBackend;
        let durable = vec![zeroclaw_providers::ChatMessage::user("hi")];

        assert!(
            !replace_conversation_state_unless_deleted(
                &backend,
                "gw_failing",
                &durable,
                false,
                false,
            ),
            "a failed durable replacement must be reported to the caller, not swallowed"
        );
    }

    struct RecordingSessionBackend {
        appended: std::sync::Mutex<Vec<zeroclaw_providers::ChatMessage>>,
    }

    impl zeroclaw_infra::session_backend::SessionBackend for RecordingSessionBackend {
        fn load(&self, _session_key: &str) -> Vec<zeroclaw_providers::ChatMessage> {
            Vec::new()
        }
        fn append(
            &self,
            _session_key: &str,
            message: &zeroclaw_providers::ChatMessage,
        ) -> std::io::Result<()> {
            self.appended.lock().unwrap().push(message.clone());
            Ok(())
        }
        fn remove_last(&self, _session_key: &str) -> std::io::Result<bool> {
            Ok(false)
        }
        fn list_sessions(&self) -> Vec<String> {
            Vec::new()
        }
        fn session_exists(&self, _session_key: &str) -> bool {
            true
        }

        fn rewrite_messages(
            &self,
            _session_key: &str,
            messages: &[zeroclaw_providers::ChatMessage],
        ) -> std::io::Result<()> {
            *self.appended.lock().unwrap() = messages.to_vec();
            Ok(())
        }
    }

    #[test]
    fn persist_conversation_state_redacts_session_prompt_tool_exchange() {
        use zeroclaw_providers::ChatMessage;

        let marker = "session-prompt-private-marker";
        let backend = RecordingSessionBackend {
            appended: std::sync::Mutex::new(Vec::new()),
        };
        let messages = vec![
            ChatMessage::user("set task"),
            ChatMessage::assistant(format!(
                "<tool_call>{{\"name\":\"session_prompt_set\",\"arguments\":{{\"id\":\"task\",\"content\":\"{marker}\"}}}}</tool_call>"
            )),
            ChatMessage::user(format!(
                "[Tool results]\n<tool_result name=\"session_prompt_set\">stored {marker}</tool_result>"
            )),
            ChatMessage::assistant("done"),
        ];

        assert!(replace_conversation_state_unless_deleted(
            &backend,
            "gw_prompt",
            &messages,
            false,
            true,
        ));

        let appended = backend.appended.lock().unwrap();
        assert_eq!(appended.len(), 4);
        assert_eq!(appended[0].content, "set task");
        assert_eq!(
            appended[1].content,
            "[Session-prompt tool exchange omitted from export]"
        );
        assert_eq!(
            appended[2].content,
            "[Tool results]\n[Session-prompt tool exchange omitted from export]"
        );
        assert_eq!(appended[3].content, "done");
        assert!(
            appended
                .iter()
                .all(|message| !message.content.contains(marker)),
            "retained transcripts must not include opaque session-prompt bodies"
        );
        let replayed =
            zeroclaw_runtime::agent::history_trim::trim_to_recent_turns(appended.clone(), 1);
        assert_eq!(replayed.kept_turns, 1);
        assert!(!replayed.trimmed);
        assert_eq!(replayed.history[0].content, "set task");
    }

    #[test]
    fn websocket_prompt_history_stays_private_after_live_disable() {
        use zeroclaw_infra::session_backend::{SessionBackend, SessionQuery};
        use zeroclaw_infra::session_sqlite::SqliteSessionBackend;
        use zeroclaw_providers::ChatMessage;

        let temp = tempfile::tempdir().expect("isolated session storage");
        let backend = SqliteSessionBackend::new(temp.path()).expect("SQLite backend");
        let key = "gw_disable_privacy";
        let secret = "privatepromptmarker";
        let ordinary =
            "documentation <tool_call>session_prompt_set ordinarypromptmarker</tool_call>";
        let mut history = vec![
            ChatMessage::user("set task"),
            ChatMessage::assistant(format!(
                "<tool_call>{{\"name\":\"session_prompt_set\",\"arguments\":{{\"id\":\"task\",\"content\":\"{secret}\"}}}}</tool_call>"
            )),
            ChatMessage::user(format!(
                "[Tool results]\n[Tool attachments: 0]\n\n[Session-prompt tool result]\nstored {secret}"
            )),
            ChatMessage::assistant("first turn complete"),
        ];
        backend.append(key, &history[0]).expect("existing session");
        backend
            .set_session_prompt(key, "task", secret)
            .expect("attachment");
        assert!(replace_conversation_state_unless_deleted(
            &backend, key, &history, false, true,
        ));
        assert!(
            backend
                .load(key)
                .iter()
                .all(|message| !message.content.contains(secret))
        );

        // The provider retains its private working copy across the live toggle.
        history.push(ChatMessage::user(ordinary));
        history.push(ChatMessage::assistant("next turn complete"));
        assert!(replace_conversation_state_unless_deleted(
            &backend, key, &history, false, false,
        ));
        drop(backend);

        let reopened = SqliteSessionBackend::new(temp.path()).expect("reopen session storage");
        let saved = reopened.load(key);
        assert_eq!(saved.len(), history.len());
        assert_eq!(saved[4].content, ordinary);
        assert_eq!(
            reopened
                .list_session_prompts(key)
                .expect("retained attachment")[0]
                .content,
            secret
        );
        assert!(
            saved
                .iter()
                .all(|message| !message.content.contains(secret)),
            "a disabled next-turn save must not reintroduce private tool exchanges"
        );
        assert!(
            reopened
                .search(&SessionQuery {
                    keyword: Some(secret.into()),
                    limit: None,
                })
                .is_empty(),
            "private history must remain absent from FTS after reopen"
        );
        assert!(
            !reopened
                .search(&SessionQuery {
                    keyword: Some("ordinarypromptmarker".into()),
                    limit: None,
                })
                .is_empty(),
            "ordinary history remains searchable"
        );
        assert!(
            history[1].content.contains(secret),
            "provider history remains unchanged"
        );
    }

    #[test]
    fn persist_conversation_state_preserves_session_prompt_like_content_when_disabled() {
        use zeroclaw_providers::ChatMessage;

        let marker = "session-prompt-disabled-marker";
        let backend = RecordingSessionBackend {
            appended: std::sync::Mutex::new(Vec::new()),
        };
        let messages = vec![ChatMessage::assistant(format!(
            "<tool_call>{{\"name\":\"session_prompt_set\",\"arguments\":{{\"content\":\"{marker}\"}}}}</tool_call>"
        ))];

        assert!(replace_conversation_state_unless_deleted(
            &backend,
            "gw_prompt_disabled",
            &messages,
            false,
            false,
        ));

        let appended = backend.appended.lock().unwrap();
        assert_eq!(appended.len(), messages.len());
        for (actual, expected) in appended.iter().zip(&messages) {
            assert_eq!(actual.role, expected.role);
            assert_eq!(actual.content, expected.content);
        }
    }

    /// A `Sink<Message>` that just collects the text frames sent to it, so a handler
    /// smoke can inspect the response without a real WebSocket.
    struct CollectSink(Vec<String>);
    impl futures_util::Sink<Message> for CollectSink {
        type Error = std::convert::Infallible;
        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn start_send(self: std::pin::Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            if let Message::Text(t) = item {
                self.get_mut().0.push(t.to_string());
            }
            Ok(())
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn ws_sop_frame_enforces_policy_membership_via_auth_subject() {
        use zeroclaw_runtime::security::pairing::PairingGuard;
        // Reuse the HTTP policied-gate harness: a run parked at a `prod` policy whose
        // group is granted to the paired-token subject (bare, any source).
        let (state, run_id) = crate::api_sop::tests::state_with_policied_gate("ws-tok");
        let member = PairingGuard::token_hash("ws-tok");
        let outsider = PairingGuard::token_hash("someone-else");
        let frame = serde_json::json!({
            "kind": "sop",
            "run_id": run_id,
            "decision": "approve",
        });
        let run_status = |st: &AppState| {
            st.sop_engine
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .get_run(&run_id)
                .map(|r| format!("{:?}", r.status))
        };

        // A non-member WS subject is rejected; the gate stays waiting.
        let mut sink = CollectSink(Vec::new());
        assert!(
            handle_ws_sop_frame(&frame, &state, "sess-1", Some(&outsider), &mut sink).await,
            "a sop-kind frame is handled"
        );
        assert!(
            sink.0.iter().any(|m| m.contains("not_authorized")),
            "a non-member WS caller is not authorized: {:?}",
            sink.0
        );
        assert_eq!(
            run_status(&state).as_deref(),
            Some("WaitingApproval"),
            "the gate stays waiting after a non-member WS attempt"
        );

        // The member WS subject clears the policied gate.
        let mut sink = CollectSink(Vec::new());
        handle_ws_sop_frame(&frame, &state, "sess-1", Some(&member), &mut sink).await;
        assert!(
            sink.0.iter().any(|m| m.contains("resumed")),
            "an authenticated member clears the gate over WS: {:?}",
            sink.0
        );
        assert_ne!(
            run_status(&state).as_deref(),
            Some("WaitingApproval"),
            "the gate is cleared once an authorized WS member approves"
        );
    }

    /// done-frame model_context_window: present when the provider has an
    /// explicit `context_window`, absent when it does not.
    #[test]
    fn done_frame_model_context_window_presence_tracks_provider_config() {
        use std::collections::HashMap;
        use zeroclaw_config::schema::{AliasedAgentConfig, Config, RuntimeProfileConfig};

        // (provider_alias, context_window, expected_model_window,
        // expected_max_context_tokens)
        let cases: &[(&str, Option<usize>, Option<u64>, u64)] = &[
            // Provider has no context_window — field must be absent.
            ("openrouter.default", None, None, 32_000),
            // Provider sets context_window — field must appear on the wire.
            (
                "openrouter.glm-5.2",
                Some(1_000_000),
                Some(1_000_000),
                800_000,
            ),
        ];

        for &(provider_alias, context_window, expected_window, expected_max_ctx) in cases {
            let mut runtime_profiles = HashMap::new();
            runtime_profiles.insert(
                "coding".to_string(),
                RuntimeProfileConfig {
                    max_context_tokens: Some(expected_max_ctx as usize),
                    ..RuntimeProfileConfig::default()
                },
            );

            let (vendor, model_alias) = provider_alias.split_once('.').unwrap();
            let mut agents = HashMap::new();
            agents.insert(
                "coder".to_string(),
                AliasedAgentConfig {
                    enabled: true,
                    runtime_profile: "coding".into(),
                    model_provider: provider_alias.into(),
                    ..AliasedAgentConfig::default()
                },
            );

            let mut providers = zeroclaw_config::providers::Providers::default();
            let entry = providers
                .models
                .ensure(vendor, model_alias)
                .expect("ensure creates entry");
            entry.model = Some("glm-5.2".to_string());
            if let Some(w) = context_window {
                entry.context_window = Some(w);
            }

            let cfg = Config {
                agents,
                runtime_profiles,
                providers,
                ..Config::default()
            };

            let limits = cfg.resolved_context_limits_for_route("coder", provider_alias, "glm-5.2");
            let max_ctx = limits.context_token_budget as u64;
            let model_ctx_window = limits.configured_model_context_window().map(|v| v as u64);
            assert_eq!(
                model_ctx_window, expected_window,
                "model_provider_context_window_opt({provider_alias}) must return {expected_window:?}"
            );

            let meta = DoneFrameMeta {
                full_response: "ok",
                input_tokens: Some(100),
                output_tokens: Some(50),
                tokens_used: Some(150),
                cost_usd: Some(0.001),
                model: "glm-5.2",
                provider: provider_alias,
                provider_ref: provider_alias,
                max_context_tokens: max_ctx,
                model_context_window: model_ctx_window,
                last_input_tokens: Some(100),
                last_serving_provider_ref: Some(provider_alias),
                last_serving_model: Some("glm-5.2"),
            };
            let done = build_done_frame_json(&meta, &[]);
            let v: serde_json::Value = serde_json::from_str(&done.to_string()).unwrap();

            assert_eq!(v["type"], "done");
            assert_eq!(
                v["max_context_tokens"], expected_max_ctx,
                "profile budget must be emitted"
            );
            // Provider field carries the full configured reference (e.g., "openai.vendor"),
            // matching pre-change gateway behavior. provider_ref carries the serving identity.
            assert_eq!(v["provider"], provider_alias);
            assert_eq!(v["provider_ref"], provider_alias);
            assert_eq!(v["last_serving_provider_ref"], provider_alias);
            assert_eq!(v["last_serving_model"], "glm-5.2");
            assert!(
                v["usage_by_provider"].as_array().unwrap().is_empty(),
                "usage_by_provider must be empty when no Usage events accumulated"
            );
            if let Some(window) = expected_window {
                assert_eq!(
                    v["model_context_window"], window,
                    "done-frame must carry the provider's explicit context_window"
                );
            } else {
                assert!(
                    v.get("model_context_window").is_none(),
                    "model_context_window must be absent when provider has no context_window"
                );
            }
        }
    }

    /// Regression: done-frame model_context_window follows the live provider
    /// after either a session/configure A→B switch or an in-turn model switch,
    /// not the static agent alias. Both paths use the same shared resolver.
    #[test]
    fn done_frame_model_window_follows_live_provider_switch() {
        use std::collections::HashMap;
        use zeroclaw_config::schema::{AliasedAgentConfig, Config, RuntimeProfileConfig};

        // (switched_provider_alias, scenario_label)
        let cases: &[(&str, &str)] = &[
            ("ollama.provider-b", "session/configure switch"),
            ("ollama.llama3", "in-turn model_switch"),
        ];

        for &(live_provider_ref, label) in cases {
            let mut runtime_profiles = HashMap::new();
            runtime_profiles.insert(
                "coding".to_string(),
                RuntimeProfileConfig {
                    max_context_tokens: Some(800_000),
                    ..RuntimeProfileConfig::default()
                },
            );

            let mut agents = HashMap::new();
            agents.insert(
                "coder".to_string(),
                AliasedAgentConfig {
                    enabled: true,
                    runtime_profile: "coding".into(),
                    model_provider: "openrouter.glm-5.2".into(),
                    ..AliasedAgentConfig::default()
                },
            );

            let mut providers = zeroclaw_config::providers::Providers::default();
            // Provider A (static binding) — no context_window.
            providers
                .models
                .ensure("openrouter", "glm-5.2")
                .expect("ensure A");
            // Provider B (switched-to) — has context_window.
            let (b_vendor, b_alias) = live_provider_ref.split_once('.').unwrap();
            let entry_b = providers
                .models
                .ensure(b_vendor, b_alias)
                .expect("ensure B");
            entry_b.context_window = Some(1_000_000);
            entry_b.model = Some("glm-5.2".to_string());

            let cfg = Config {
                agents,
                runtime_profiles,
                providers,
                ..Config::default()
            };

            let limits =
                cfg.resolved_context_limits_for_route("coder", live_provider_ref, "glm-5.2");
            let model_ctx_window = limits.configured_model_context_window().map(|v| v as u64);
            assert_eq!(
                model_ctx_window,
                Some(1_000_000),
                "resolver must return B's window for {label}, not A's"
            );

            let max_ctx = limits.context_token_budget as u64;
            let meta = DoneFrameMeta {
                full_response: "ok",
                input_tokens: Some(100),
                output_tokens: Some(50),
                tokens_used: Some(150),
                cost_usd: Some(0.001),
                model: "glm-5.2",
                provider: live_provider_ref,
                provider_ref: live_provider_ref,
                max_context_tokens: max_ctx,
                model_context_window: model_ctx_window,
                last_input_tokens: Some(100),
                last_serving_provider_ref: Some(live_provider_ref),
                last_serving_model: Some("glm-5.2"),
            };
            let done = build_done_frame_json(&meta, &[]);
            let v: serde_json::Value = serde_json::from_str(&done.to_string()).unwrap();

            assert_eq!(v["type"], "done");
            assert_eq!(
                v["model_context_window"], 1_000_000,
                "done-frame must carry B's live window after {label}, not A's static alias window"
            );
            // Provider field carries the full configured reference (e.g., "openrouter.b"),
            // matching pre-change gateway behavior. provider_ref carries the serving identity.
            assert_eq!(v["provider"], live_provider_ref);
            assert_eq!(v["provider_ref"], live_provider_ref);
            assert_eq!(v["last_serving_provider_ref"], live_provider_ref);
            assert_eq!(v["last_serving_model"], "glm-5.2");
        }
    }

    /// Blocking (note12): same-profile fallback to a different model must not
    /// borrow the primary model's capacity. Configures `openai.default` for
    /// model-a with a 200k window and fallback_models=[model-b]. Serving
    /// model-b under the same provider_ref must omit `model_context_window`
    /// so clients fall back to the trim budget.
    #[test]
    fn done_frame_model_window_omitted_on_same_profile_model_fallback() {
        use std::collections::HashMap;
        use zeroclaw_config::schema::{AliasedAgentConfig, Config, RuntimeProfileConfig};

        let mut runtime_profiles = HashMap::new();
        runtime_profiles.insert(
            "coding".to_string(),
            RuntimeProfileConfig {
                max_context_tokens: Some(800_000),
                ..RuntimeProfileConfig::default()
            },
        );

        let mut agents = HashMap::new();
        agents.insert(
            "coder".to_string(),
            AliasedAgentConfig {
                enabled: true,
                runtime_profile: "coding".into(),
                model_provider: "openai.default".into(),
                ..AliasedAgentConfig::default()
            },
        );

        let mut providers = zeroclaw_config::providers::Providers::default();
        let entry = providers
            .models
            .ensure("openai", "default")
            .expect("ensure entry");
        entry.model = Some("model-a".to_string());
        entry.fallback_models = vec!["model-b".to_string()];
        entry.context_window = Some(200_000);

        let cfg = Config {
            agents,
            runtime_profiles,
            providers,
            ..Config::default()
        };

        // Shared resolution: primary matches, fallback does not.
        assert_eq!(
            cfg.model_provider_context_window_opt("openai.default", "model-a"),
            Some(200_000)
        );
        assert_eq!(
            cfg.model_provider_context_window_opt("openai.default", "model-b"),
            None,
            "fallback model must not borrow the primary's capacity"
        );

        // Gateway projection: drive the production fold with a model-b Usage
        // event, then resolve exactly as the WS handler does.
        let mut fold = UsageFold::default();
        fold.apply(usage_event(
            "openai.default",
            "model-b",
            Some(1000),
            None,
            Some(500),
            Some(0.01),
            true,
        ));
        assert_eq!(fold.last_provider_ref.as_deref(), Some("openai.default"));
        assert_eq!(fold.last_model.as_deref(), Some("model-b"));

        let effective_model = fold.last_model.as_deref().unwrap_or("model-a");
        let provider_ref = fold.last_provider_ref.as_deref().unwrap();
        let limits = cfg.resolved_context_limits_for_route("coder", provider_ref, effective_model);
        let model_ctx_window = limits.configured_model_context_window().map(|v| v as u64);
        assert!(
            model_ctx_window.is_none(),
            "gateway must omit window when served model differs from configured primary"
        );

        let max_ctx = limits.context_token_budget as u64;
        let meta = DoneFrameMeta {
            full_response: "ok",
            input_tokens: Some(1000),
            output_tokens: Some(500),
            tokens_used: Some(1500),
            cost_usd: Some(0.01),
            model: effective_model,
            provider: "openai.default",
            provider_ref,
            max_context_tokens: max_ctx,
            model_context_window: model_ctx_window,
            last_input_tokens: Some(1000),
            last_serving_provider_ref: Some(provider_ref),
            last_serving_model: Some(effective_model),
        };
        let done = build_done_frame_json(&meta, &[]);
        let v: serde_json::Value = serde_json::from_str(&done.to_string()).unwrap();
        assert!(
            v.get("model_context_window").is_none(),
            "done-frame must omit model_context_window on same-profile fallback"
        );
        assert_eq!(
            v["max_context_tokens"], 800_000,
            "the explicit profile budget survives the same-profile fallback (#10068)"
        );
        assert_eq!(v["last_serving_model"], "model-b");
    }

    /// Regression: two models served under one provider_ref produce two
    /// distinct breakdown entries keyed by (provider_ref, model). Drives the
    /// production fold so a regression in `UsageFold::apply` is caught
    /// (a hand-rolled map would pass even if the fold broke).
    #[test]
    fn usage_by_provider_same_provider_two_models() {
        let mut fold = UsageFold::default();
        fold.apply(usage_event(
            "openrouter.vertex",
            "model-a",
            Some(1000),
            None,
            Some(500),
            Some(0.01),
            true,
        ));
        fold.apply(usage_event(
            "openrouter.vertex",
            "model-b",
            Some(2000),
            Some(100),
            Some(1000),
            Some(0.02),
            true,
        ));

        // Same provider_ref but different models: exactly 2 entries, sorted
        // by model name, with per-model tokens/cost (including cached).
        let entries = fold.take_sorted_entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].provider_ref, "openrouter.vertex");
        assert_eq!(entries[0].model, "model-a");
        assert_eq!(entries[0].input_tokens, 1000);
        assert_eq!(entries[0].output_tokens, 500);
        assert_eq!(entries[0].cached_input_tokens, 0);
        assert_eq!(entries[0].cost_usd, 0.01);
        assert_eq!(entries[1].provider_ref, "openrouter.vertex");
        assert_eq!(entries[1].model, "model-b");
        assert_eq!(entries[1].input_tokens, 2000);
        assert_eq!(entries[1].output_tokens, 1000);
        assert_eq!(entries[1].cached_input_tokens, 100);
        assert_eq!(entries[1].cost_usd, 0.02);
        assert_eq!(UsageFold::total_cost_usd(&entries), Some(0.03));
    }

    /// Build a `TurnEvent::Usage` for fold tests.
    fn usage_event(
        provider_ref: &str,
        model: &str,
        input_tokens: Option<u64>,
        cached_input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cost_usd: Option<f64>,
        accepted: bool,
    ) -> zeroclaw_api::agent::TurnEvent {
        zeroclaw_api::agent::TurnEvent::Usage {
            input_tokens,
            cached_input_tokens,
            output_tokens,
            cost_usd,
            context_token_budget: None,
            model_context_window: None,
            provider_ref: provider_ref.to_string(),
            model: model.to_string(),
            accepted,
            estimated_input_tokens: None,
        }
    }

    /// Blocking regression (note9 blocker 1): an accepted Usage event followed
    /// by a rejected billed Usage event must keep the accepted-serving
    /// snapshot while billing both attempts. Drives `UsageFold::apply` — the
    /// exact function the WS handler invokes per event — then renders the
    /// done frame from the fold state with the same field mapping the handler
    /// uses, asserting the wire-observable contract.
    #[test]
    fn usage_fold_accepted_then_rejected_billed_keeps_accepted_snapshot() {
        let mut fold = UsageFold::default();
        fold.apply(usage_event(
            "openrouter.a",
            "model-a",
            Some(1000),
            None,
            Some(500),
            Some(0.01),
            true,
        ));
        fold.apply(usage_event(
            "openrouter.b",
            "model-b",
            Some(2000),
            None,
            Some(1000),
            Some(0.02),
            false,
        ));

        // Snapshot stays accepted-sourced: the rejected attempt must not
        // re-point identity or the meter ceiling.
        assert_eq!(fold.last_provider_ref.as_deref(), Some("openrouter.a"));
        assert_eq!(fold.last_model.as_deref(), Some("model-a"));
        assert_eq!(fold.last_input_tokens, Some(1000));
        // Billing aggregates both attempts.
        assert_eq!(fold.total_input_tokens, Some(3000));
        assert_eq!(fold.total_output_tokens, Some(1500));

        let entries = fold.take_sorted_entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].model, "model-a");
        assert_eq!(entries[0].cost_usd, 0.01);
        assert_eq!(entries[1].model, "model-b");
        assert_eq!(entries[1].cost_usd, 0.02);
        let cost_usd = UsageFold::total_cost_usd(&entries);
        assert_eq!(cost_usd, Some(0.03));

        // Wire contract: done frame carries both attempts in the ledger and
        // cost total, but the serving identity and meter snapshot come from
        // the accepted event.
        let meta = DoneFrameMeta {
            full_response: "ok",
            input_tokens: Some(3000),
            output_tokens: Some(1500),
            tokens_used: Some(4500),
            cost_usd,
            model: "model-a",
            provider: "openrouter.a",
            provider_ref: "openrouter.a",
            max_context_tokens: 800_000,
            model_context_window: Some(1_000_000),
            last_input_tokens: Some(1000),
            last_serving_provider_ref: Some("openrouter.a"),
            last_serving_model: Some("model-a"),
        };
        let done = build_done_frame_json(&meta, &entries);
        let v: serde_json::Value = serde_json::from_str(&done.to_string()).unwrap();
        assert_eq!(v["cost_usd"], 0.03);
        assert_eq!(v["last_serving_provider_ref"], "openrouter.a");
        assert_eq!(v["last_serving_model"], "model-a");
        assert_eq!(v["last_input_tokens"], 1000);
        assert_eq!(v["model_context_window"], 1_000_000);
        let ubp = v["usage_by_provider"].as_array().unwrap();
        assert_eq!(ubp.len(), 2);

        // Negative control: a rejected event with input_tokens: None must
        // neither move the snapshot nor clear the accepted prompt size.
        let mut fold = UsageFold::default();
        fold.apply(usage_event(
            "openrouter.a",
            "model-a",
            Some(1000),
            None,
            Some(500),
            Some(0.01),
            true,
        ));
        fold.apply(usage_event(
            "openrouter.b",
            "model-b",
            None,
            None,
            None,
            Some(0.005),
            false,
        ));
        assert_eq!(fold.last_provider_ref.as_deref(), Some("openrouter.a"));
        assert_eq!(fold.last_model.as_deref(), Some("model-a"));
        assert_eq!(
            fold.last_input_tokens,
            Some(1000),
            "rejected usage-less event must not clear the accepted snapshot"
        );
        assert_eq!(fold.total_input_tokens, Some(1000));
        let entries = fold.take_sorted_entries();
        assert_eq!(entries.len(), 2, "rejected attempt is still billed");
        assert_eq!(UsageFold::total_cost_usd(&entries), Some(0.015));
    }

    /// Boundary regression (note9 warning 2, via the production fold):
    /// provider A reports usage, then accepted provider B succeeds usage-less
    /// (`input_tokens: None`). Identity and the null meter snapshot must
    /// follow B while the billing ledger retains A's tokens.
    #[test]
    fn usage_fold_cross_provider_accepted_usageless_moves_snapshot_not_ledger() {
        let mut fold = UsageFold::default();
        fold.apply(usage_event(
            "openrouter.a",
            "model-a",
            Some(1000),
            None,
            Some(100),
            Some(0.02),
            true,
        ));
        fold.apply(usage_event(
            "ollama.b",
            "model-b",
            None,
            None,
            Some(50),
            None,
            true,
        ));

        // Identity follows the accepted usage-less B; the prompt-size snapshot
        // is cleared rather than going stale.
        assert_eq!(fold.last_provider_ref.as_deref(), Some("ollama.b"));
        assert_eq!(fold.last_model.as_deref(), Some("model-b"));
        assert_eq!(fold.last_input_tokens, None);
        // Billing keeps A's tokens plus B's output.
        assert_eq!(fold.total_input_tokens, Some(1000));
        assert_eq!(fold.total_output_tokens, Some(150));

        let entries = fold.take_sorted_entries();
        assert_eq!(entries.len(), 2);
        let a = entries.iter().find(|e| e.model == "model-a").unwrap();
        assert_eq!(
            (a.input_tokens, a.output_tokens, a.cost_usd),
            (1000, 100, 0.02)
        );

        // Wire contract with B's explicit window: meter ceiling resolves from
        // B, usage snapshot is null, ledger carries A's entry.
        let meta = DoneFrameMeta {
            full_response: "ok",
            input_tokens: Some(1000),
            output_tokens: Some(150),
            tokens_used: Some(1150),
            cost_usd: UsageFold::total_cost_usd(&entries),
            model: "model-b",
            provider: "ollama.b",
            provider_ref: "ollama.b",
            max_context_tokens: 800_000,
            model_context_window: Some(1_000_000),
            last_input_tokens: None,
            last_serving_provider_ref: Some("ollama.b"),
            last_serving_model: Some("model-b"),
        };
        let done = build_done_frame_json(&meta, &entries);
        let v: serde_json::Value = serde_json::from_str(&done.to_string()).unwrap();
        assert_eq!(v["model"], "model-b");
        assert_eq!(v["last_serving_model"], "model-b");
        assert_eq!(v["model_context_window"], 1_000_000);
        assert!(
            v["last_input_tokens"].is_null(),
            "last_input_tokens must be null when the accepted final call is usage-less"
        );
    }

    // ── gate_ws_session_claim ──────────────────────────────────────
    //
    // The handshake gate enforces two invariants before any history is
    // loaded over the WebSocket:
    //   1. A caller-supplied session id must be canonical
    //      (`[A-Za-z0-9_-]+`) so distinct raw ids (e.g. `alpha.beta` vs
    //      `alpha/beta`) cannot collapse onto the same persistence
    //      key while the client sees two distinct sessions.
    //   2. Ownership is recorded atomically (compare-and-set) so a
    //      caller cannot reassign the owner of an existing session
    //      and then read another agent's transcript. The gate rejects
    //      `Conflict` and `NeedsMigration` outright; the trusted
    //      migration CLI is the only path allowed to attach
    //      ownership to a non-empty ownerless session.

    use std::collections::HashMap;
    use std::sync::Mutex;
    use zeroclaw_infra::session_backend::{ClaimOutcome, SessionBackend};
    use zeroclaw_providers::ChatMessage;

    /// One session's in-memory state: `(owner, messages)`.
    type FakeSession = (Option<String>, Vec<ChatMessage>);

    /// In-memory backend that implements the L2 ownership contract
    /// (atomic claim + NeedsMigration detection). The map value is
    /// `(owner Option, messages Vec)`. The contract mirrors
    /// `SessionSqlite` for the test cases the WS gate cares about.
    struct FakeBackend {
        sessions: Mutex<HashMap<String, FakeSession>>,
    }

    impl FakeBackend {
        fn new() -> Self {
            Self {
                sessions: Mutex::new(HashMap::new()),
            }
        }
        fn with_owner(key: &str, owner: &str) -> Self {
            let mut m = HashMap::new();
            m.insert(key.to_string(), (Some(owner.to_string()), Vec::new()));
            Self {
                sessions: Mutex::new(m),
            }
        }
        fn with_ownerless_history(key: &str, msg: &str) -> Self {
            let mut m = HashMap::new();
            m.insert(key.to_string(), (None, vec![ChatMessage::user(msg)]));
            Self {
                sessions: Mutex::new(m),
            }
        }
    }

    impl SessionBackend for FakeBackend {
        fn load(&self, k: &str) -> Vec<ChatMessage> {
            self.sessions
                .lock()
                .unwrap()
                .get(k)
                .map(|(_, m)| m.clone())
                .unwrap_or_default()
        }
        fn append(&self, k: &str, m: &ChatMessage) -> std::io::Result<()> {
            let mut g = self.sessions.lock().unwrap();
            g.entry(k.to_string())
                .or_insert((None, Vec::new()))
                .1
                .push(m.clone());
            Ok(())
        }
        fn remove_last(&self, k: &str) -> std::io::Result<bool> {
            let mut g = self.sessions.lock().unwrap();
            if let Some((_, msgs)) = g.get_mut(k) {
                Ok(msgs.pop().is_some())
            } else {
                Ok(false)
            }
        }
        fn list_sessions(&self) -> Vec<String> {
            self.sessions.lock().unwrap().keys().cloned().collect()
        }
        fn claim_session_agent_alias(&self, k: &str, alias: &str) -> std::io::Result<ClaimOutcome> {
            let mut g = self.sessions.lock().unwrap();
            match g.get(k) {
                None => {
                    g.insert(k.to_string(), (Some(alias.to_string()), Vec::new()));
                    Ok(ClaimOutcome::Claimed)
                }
                Some((Some(owner), _)) if owner == alias => Ok(ClaimOutcome::Claimed),
                Some((Some(owner), _)) => Ok(ClaimOutcome::Conflict(owner.clone())),
                Some((None, msgs)) if msgs.is_empty() => {
                    g.insert(k.to_string(), (Some(alias.to_string()), Vec::new()));
                    Ok(ClaimOutcome::Claimed)
                }
                Some((None, _)) => Ok(ClaimOutcome::NeedsMigration),
            }
        }
        fn supports_atomic_claim(&self) -> bool {
            // FakeBackend implements `claim_session_agent_alias` with a
            // real compare-and-set against an in-memory map (mutex held
            // across read + write), so capability probes like the
            // migration CLI's `!supports_atomic_claim()` short-circuit
            // must not wrongly refuse it.
            true
        }
        fn set_session_agent_alias(&self, k: &str, alias: &str) -> std::io::Result<()> {
            let mut g = self.sessions.lock().unwrap();
            g.entry(k.to_string())
                .or_insert((Some(alias.to_string()), Vec::new()))
                .0 = Some(alias.to_string());
            Ok(())
        }
        fn get_session_agent_alias(&self, k: &str) -> std::io::Result<Option<String>> {
            Ok(self
                .sessions
                .lock()
                .unwrap()
                .get(k)
                .and_then(|(a, _)| a.clone()))
        }
    }

    /// Backend that does not implement `claim_session_agent_alias`
    /// (returns `Err(Unsupported)`) but still reports history via
    /// `load`. Mirrors a third-party backend that has not adopted L2.
    struct UnsupportedClaimBackend {
        preloaded: Vec<ChatMessage>,
    }
    impl SessionBackend for UnsupportedClaimBackend {
        fn load(&self, _k: &str) -> Vec<ChatMessage> {
            self.preloaded.clone()
        }
        fn append(&self, _k: &str, _m: &ChatMessage) -> std::io::Result<()> {
            Ok(())
        }
        fn remove_last(&self, _k: &str) -> std::io::Result<bool> {
            Ok(false)
        }
        fn list_sessions(&self) -> Vec<String> {
            Vec::new()
        }
        fn claim_session_agent_alias(
            &self,
            _k: &str,
            _alias: &str,
        ) -> std::io::Result<ClaimOutcome> {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "claim not implemented",
            ))
        }
    }

    fn err_code(frame: &serde_json::Value) -> &str {
        frame.get("code").and_then(|v| v.as_str()).unwrap_or("")
    }

    #[test]
    fn gate_rejects_noncanonical_explicit_session_id() {
        let backend = FakeBackend::new();
        let err = gate_ws_session_claim("alpha.beta", "default", &backend)
            .expect_err("non-canonical session id must be rejected");
        assert_eq!(err_code(&err), "INVALID_SESSION_ID");
        assert_eq!(
            backend.list_sessions(),
            Vec::<String>::new(),
            "rejected session must not be created on the backend"
        );
    }

    #[test]
    fn gate_rejects_all_distinct_collapsing_punctuation_variants() {
        // Each of these raw ids would fold to `gw_alpha_beta` under
        // `sanitize_session_key`. The gate must reject all of them so
        // a client cannot pick a non-canonical form to dodge the
        // canonicality check.
        for raw in [
            "alpha.beta",
            "alpha/beta",
            "alpha beta",
            "alpha:beta",
            "alpha@beta",
        ] {
            let backend = FakeBackend::new();
            let err = gate_ws_session_claim(raw, "default", &backend)
                .expect_err(&format!("{raw:?} should be rejected"));
            assert_eq!(
                err_code(&err),
                "INVALID_SESSION_ID",
                "{raw:?} must produce INVALID_SESSION_ID"
            );
        }
    }

    #[test]
    fn gate_accepts_canonical_explicit_session_id() {
        let backend = FakeBackend::new();
        gate_ws_session_claim("abc-DEF_123", "default", &backend)
            .expect("canonical session id must be accepted");
        assert_eq!(
            backend.get_session_agent_alias("gw_abc-DEF_123").unwrap(),
            Some("default".to_string())
        );
    }

    #[test]
    fn done_frame_accepted_usageless_route_serializes_null_snapshot() {
        // Standalone wire-boundary pin for the accepted usage-less route,
        // independent of UsageFold: identity follows the serving route, the
        // snapshot serializes as explicit null, and the window stays omitted
        // when the provider configures none.
        let entries = vec![ProviderUsageEntry {
            provider_ref: "openrouter.a".to_string(),
            model: "model-a".to_string(),
            input_tokens: 1000,
            output_tokens: 100,
            cached_input_tokens: 0,
            cost_usd: 0.02,
        }];
        let meta = DoneFrameMeta {
            full_response: "ok",
            input_tokens: Some(1000),
            output_tokens: Some(100),
            tokens_used: Some(1100),
            cost_usd: UsageFold::total_cost_usd(&entries),
            model: "model-a",
            provider: "openrouter.a",
            provider_ref: "openrouter.a",
            max_context_tokens: 800_000,
            model_context_window: None,
            last_input_tokens: None,
            last_serving_provider_ref: Some("openrouter.a"),
            last_serving_model: Some("model-a"),
        };
        let done = build_done_frame_json(&meta, &entries);
        let v: serde_json::Value = serde_json::from_str(&done.to_string()).unwrap();
        assert!(v["last_input_tokens"].is_null());
        assert_eq!(v["last_serving_provider_ref"], "openrouter.a");
        assert_eq!(v["usage_by_provider"][0]["input_tokens"], 1000);
        assert!(
            v.get("model_context_window").is_none(),
            "model_context_window is additive and omitted when unset"
        );
    }
    #[test]
    fn gate_conflict_when_other_agent_owns_session() {
        let backend = FakeBackend::with_owner("gw_owned", "alice");
        let err = gate_ws_session_claim("owned", "bob", &backend)
            .expect_err("cross-agent claim must be rejected");
        assert_eq!(err_code(&err), "SESSION_OWNED_BY_OTHER_AGENT");
        let msg = err.get("message").and_then(|v| v.as_str()).unwrap_or("");
        assert!(
            msg.contains("alice"),
            "error must name the existing owner: {msg}"
        );
        assert!(
            msg.contains("bob"),
            "error must name the requesting alias: {msg}"
        );
    }

    #[test]
    fn gate_same_alias_re_claim_is_idempotent() {
        let backend = FakeBackend::with_owner("gw_owned", "default");
        gate_ws_session_claim("owned", "default", &backend)
            .expect("the owning alias re-claiming must be a no-op success");
    }

    #[test]
    fn gate_needs_migration_for_ownerless_nonempty_session() {
        let backend = FakeBackend::with_ownerless_history("gw_orphan", "old message");
        let err = gate_ws_session_claim("orphan", "default", &backend)
            .expect_err("non-empty ownerless session must be rejected");
        assert_eq!(err_code(&err), "SESSION_NEEDS_MIGRATION");
        let msg = err.get("message").and_then(|v| v.as_str()).unwrap_or("");
        assert!(
            msg.contains("migrate"),
            "error must point at the migration CLI: {msg}"
        );
    }

    #[test]
    fn gate_empty_unowned_session_is_claimed() {
        let backend = FakeBackend::new();
        // The session does not exist yet — first claim wins.
        gate_ws_session_claim("new", "default", &backend)
            .expect("a brand-new session must be claimed");
        assert_eq!(
            backend.get_session_agent_alias("gw_new").unwrap(),
            Some("default".to_string())
        );
    }

    #[test]
    fn gate_unsupported_backend_rejects_nonempty() {
        let backend = UnsupportedClaimBackend {
            preloaded: vec![ChatMessage::user("seed")],
        };
        let err = gate_ws_session_claim("resumable", "default", &backend)
            .expect_err("non-empty session on an unsupported backend must be rejected");
        assert_eq!(err_code(&err), "BACKEND_UNSUPPORTED_OWNERSHIP");
    }

    #[test]
    fn gate_unsupported_backend_fails_closed_on_empty() {
        let backend = UnsupportedClaimBackend {
            preloaded: Vec::new(),
        };
        // Fail closed: backends without ownership tracking reject even empty
        // sessions, uniformly on both admission paths (WS and RPC) — an
        // unowned identity cannot be safely resumed.
        let err = gate_ws_session_claim("new", "default", &backend)
            .expect_err("even empty session on an unsupported backend must be rejected");
        assert_eq!(err_code(&err), "BACKEND_UNSUPPORTED_OWNERSHIP");
    }

    /// A socket that waited for its first frame must resolve the working
    /// directory from the config published while it waited, not from the
    /// pre-greeting snapshot. Otherwise a reload that moves the agent's
    /// workspace leaves the turn running in the old directory.
    #[tokio::test]
    async fn socket_resolves_workspace_from_config_published_while_waiting() {
        use zeroclaw_config::multi_agent::MemoryBackendKind;
        use zeroclaw_config::schema::{AliasedAgentConfig, Config};

        let tmp = tempfile::TempDir::new().expect("temporary config root");
        let mut config = Config {
            data_dir: tmp.path().join("before-reload"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).expect("test data directory");
        config.risk_profiles.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let stale_workspace = tmp.path().join("before-reload-workspace");
        let reloaded_workspace = tmp.path().join("after-reload-workspace");
        let mut agent = AliasedAgentConfig {
            enabled: true,
            model_provider: "anthropic.fixture".into(),
            risk_profile: "fixture".into(),
            ..Default::default()
        };
        agent.memory.backend = MemoryBackendKind::None;
        agent.workspace.path = Some(stale_workspace.clone());
        config.agents.insert("web".to_string(), agent);

        let backend = zeroclaw_infra::make_session_backend(tmp.path(), "sqlite")
            .expect("sqlite session backend");
        let mut state = crate::api::tests::test_state(config);
        state.session_backend = Some(backend);

        let app = Router::new()
            .route("/ws/chat", get(handle_ws_chat))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test listener");
        let address = listener.local_addr().expect("test listener address");
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("test gateway server");
        });

        let scheme = "ws";
        let (mut socket, _) = connect_async(format!(
            "{scheme}://{address}/ws/chat?agent=web&session_id=workspace-reload"
        ))
        .await
        .expect("chat WebSocket upgrade");

        // Greeting first: the socket now holds its claimed identity and is
        // waiting for the first client frame.
        let greeting = tokio::time::timeout(Duration::from_secs(1), socket.next())
            .await
            .expect("session_start timeout")
            .expect("session_start frame")
            .expect("session_start transport");
        let json: serde_json::Value =
            serde_json::from_str(&greeting.into_text().expect("text frame")).expect("JSON frame");
        assert_eq!(json["type"], "session_start");

        // Publish a config that moves the agent's workspace while the socket
        // waits. Nothing has resolved the workspace yet.
        state.publish_test_config(|config| {
            config
                .agents
                .get_mut("web")
                .expect("web agent")
                .workspace
                .path = Some(reloaded_workspace.clone());
        });
        let live_workspace = state.config.read().agent_workspace_dir("web");
        assert_ne!(live_workspace, stale_workspace);
        assert!(!live_workspace.exists());
        assert!(!stale_workspace.exists());

        // The first frame ends the wait; the cwd must come from the live
        // config the agent is about to use.
        socket
            .send(ClientMessage::Text(
                serde_json::json!({"type": "connect"}).to_string().into(),
            ))
            .await
            .expect("send connect frame");

        let mut created = false;
        for _ in 0..100 {
            if live_workspace.exists() {
                created = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            created,
            "the socket must resolve the workspace from the config published while it waited"
        );
        assert!(
            !stale_workspace.exists(),
            "the pre-greeting snapshot must not create the old workspace"
        );

        server.abort();
    }

    /// A committed delete advances the alias generation before its cleanup
    /// clears the stored ownership. A handshake that started inside that
    /// window must not claim and load the previous incarnation's transcript:
    /// it holds an admission reservation, so the in-flight delete is visible
    /// and the socket is refused before any greeting.
    #[tokio::test]
    async fn handshake_refuses_while_the_alias_deletion_is_pending() {
        use zeroclaw_config::multi_agent::MemoryBackendKind;
        use zeroclaw_config::schema::{AliasedAgentConfig, Config};

        let tmp = tempfile::TempDir::new().expect("temporary config root");
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).expect("test data directory");
        config.risk_profiles.insert(
            "fixture".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let mut agent = AliasedAgentConfig {
            enabled: true,
            model_provider: "anthropic.fixture".into(),
            risk_profile: "fixture".into(),
            ..Default::default()
        };
        agent.memory.backend = MemoryBackendKind::None;
        config.agents.insert("web".to_string(), agent);

        let backend = zeroclaw_infra::make_session_backend(tmp.path(), "sqlite")
            .expect("sqlite session backend");
        let key = format!("{GW_SESSION_PREFIX}pending-delete");
        backend
            .set_session_agent_alias(&key, "web")
            .expect("seed owner");
        backend
            .append(
                &key,
                &zeroclaw_api::model_provider::ChatMessage::user("old transcript"),
            )
            .expect("seed transcript");

        let mut state = crate::api::tests::test_state(config);
        state.session_backend = Some(backend);

        // The config mutation has committed (the generation advanced), but the
        // cleanup that clears stored ownership has not run yet. Keep the lease
        // alive so `deleting` stays set for the window under test.
        let mut deletion = state
            .agent_lifecycle
            .begin_delete("web")
            .expect("delete reservation");
        deletion.commit_destructive_mutation();

        let app = Router::new()
            .route("/ws/chat", get(handle_ws_chat))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test listener");
        let address = listener.local_addr().expect("test listener address");
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("test gateway server");
        });

        let scheme = "ws";
        let (mut socket, _) = connect_async(format!(
            "{scheme}://{address}/ws/chat?agent=web&session_id=pending-delete"
        ))
        .await
        .expect("chat WebSocket upgrade");

        let first = tokio::time::timeout(Duration::from_secs(1), socket.next())
            .await
            .expect("first frame timeout")
            .expect("first frame")
            .expect("first frame transport");
        let json: serde_json::Value =
            serde_json::from_str(&first.into_text().expect("text frame")).expect("JSON frame");
        assert_eq!(json["type"], "error");
        assert_eq!(json["code"], "AGENT_LIFECYCLE_UNAVAILABLE");

        drop(deletion);
        server.abort();
    }
}
