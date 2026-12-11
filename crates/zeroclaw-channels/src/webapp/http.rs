//! axum router, handlers, auth extractor and SSE for the webapp channel.
//!
//! Every `/api/*` response is JSON; error bodies are `{"error": "<key>"}`.
//! Security headers ride on every response. Message text is never logged.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::extract::connect_info::ConnectInfo;
use axum::extract::{FromRequestParts, Query, State};
use axum::http::{StatusCode, header};
use axum::response::sse::{Event, KeepAlive};
use axum::response::{IntoResponse, Response, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::Stream;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify, mpsc};
use tokio_util::sync::CancellationToken;

use zeroclaw_api::channel::ChannelMessage;

use crate::webapp::{manifest_response, pairing, push, static_asset, store};

/// Maximum inbound text length, in characters.
const MAX_TEXT_CHARS: usize = 16_000;

/// Upper bound on the app-supplied idempotency key.
const MAX_CLIENT_MSG_ID_LEN: usize = 128;

/// JSON request bodies beyond this are rejected.
const JSON_BODY_LIMIT: usize = 64 * 1024;

/// `last_seen_at` is refreshed at most this often per device.
const LAST_SEEN_THROTTLE_MILLIS: i64 = 60_000;

/// SSE heartbeat comment interval.
const SSE_PING_INTERVAL_SECS: u64 = 25;

/// Everything the HTTP layer shares: the store, the orchestrator channel,
/// and the live-update machinery.
#[derive(Clone)]
pub struct AppState {
    pub alias: String,
    /// Single source for the app title: it titles push
    /// notifications and the PWA chrome (tab title, header, installed-app
    /// label). Comes from the channel's `notification_title` config.
    pub title: String,
    pub store: Arc<Mutex<store::Store>>,
    /// Orchestrator receiver. Present for the daemon's listener; one-shot
    /// instances build no router, so nothing sends through a `None` here.
    pub tx: Option<mpsc::Sender<ChannelMessage>>,
    pub peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    /// Woken whenever this process writes rows, so open streams update
    /// without waiting for the poll tick.
    pub notify: Arc<Notify>,
    pub pair_limiter: Arc<pairing::PairRateLimiter>,
    /// Cancels every live-update stream on shutdown, the same token the
    /// listener drains on.
    pub cancel: CancellationToken,
}

/// Build the full router. `serve.rs` serves it with connect-info so the
/// pairing rate limiter sees real client addresses.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(get_index))
        .route("/app.js", get(get_app_js))
        .route("/style.css", get(get_style_css))
        .route("/sw.js", get(get_sw_js))
        .route("/manifest.webmanifest", get(get_manifest))
        .route("/icon.png", get(get_icon))
        .route("/api/health", get(get_health))
        .route("/api/pair", post(post_pair))
        .route("/api/me", get(get_me))
        .route("/api/messages", post(post_messages))
        .route("/api/sync", get(get_sync))
        .route("/api/stream", get(get_stream))
        .route("/api/retention", get(get_retention).put(put_retention))
        .route("/api/logout", post(post_logout))
        .route(
            "/api/push/subscription",
            post(post_push_subscription).delete(delete_push_subscription),
        )
        .fallback(not_found)
        .layer(axum::extract::DefaultBodyLimit::max(JSON_BODY_LIMIT))
        .layer(axum::middleware::from_fn(security_headers))
        .with_state(state)
}

// ── error responses ──────────────────────────────────────────────

#[derive(Serialize)]
struct ApiError {
    error: &'static str,
}

fn api_error(status: StatusCode, key: &'static str) -> Response {
    (status, Json(ApiError { error: key })).into_response()
}

fn unauthorized() -> Response {
    api_error(StatusCode::UNAUTHORIZED, "unauthorized")
}

fn internal() -> Response {
    api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal")
}

fn log_server_error(err: &anyhow::Error, what: &str) {
    ::zeroclaw_log::record!(
        ERROR,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"error": zeroclaw_runtime::security::scrub(&format!("{err:#}")), "what": what})),
        "webapp: request failed"
    );
}

/// Publish a stored message's history event, turning a storage failure into
/// a 500 so a client retrying the same client_msg_id can complete it.
async fn publish_history(state: &AppState, user: &str, id: i64) -> Option<Response> {
    let mut store = state.store.lock().await;
    match store.publish_inbound_message(user, id) {
        Ok(()) => None,
        Err(err) => {
            log_server_error(&err.context("webapp: publish failed"), "messages");
            Some(internal())
        }
    }
}

/// One diagnostic line at INFO (the level the journal keeps by default).
/// Never pass message text, tokens or codes.
fn note(action: ::zeroclaw_log::Action, attrs: serde_json::Value, message: &str) {
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), action).with_attrs(attrs),
        message
    );
}

// ── security headers ─────────────────────────────────────────────

const CSP: &str = "default-src 'self'; connect-src 'self'; frame-ancestors 'none'; \
base-uri 'none'";

async fn security_headers(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let is_api = req.uri().path().starts_with("/api/");
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static(CSP),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
    if is_api {
        headers.insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
    }
    res
}

// ── auth extractor ───────────────────────────────────────────────

/// An authenticated, still-allowed device. Constructed from
/// `Authorization: Bearer <token>`; the token is looked up by SHA-256 and
/// the device's user is re-checked against the peer allowlist **at request
/// time**, so removing someone from `peer_groups` locks them out immediately.
pub struct AuthDevice {
    pub device_id: String,
    pub user: String,
}

impl FromRequestParts<AppState> for AuthDevice {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let bearer = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim);
        let Some(bearer) = bearer else {
            return Err(unauthorized());
        };
        let token_sha = pairing::token_sha256(bearer);
        let device = {
            let store = state.store.lock().await;
            match store.active_device_by_token(&token_sha) {
                Ok(device) => device,
                Err(err) => {
                    log_server_error(&err.context("webapp: device lookup failed"), "auth");
                    return Err(internal());
                }
            }
        };
        let Some(device) = device else {
            // A token was presented but matches no active device: revoked,
            // signed out, or from another install. The app goes back to its
            // pairing screen.
            note(
                ::zeroclaw_log::Action::Reject,
                serde_json::json!({"path": parts.uri.path()}),
                "webapp: request with an unknown or revoked device token; app must pair again",
            );
            return Err(unauthorized());
        };
        let peers = (state.peer_resolver)();
        if !crate::allowlist::is_user_allowed(
            &peers,
            &device.user,
            crate::allowlist::Match::Sensitive,
        ) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_attrs(serde_json::json!({"user": device.user, "device_id": device.id})),
                &format!(
                    "webapp.{alias}: user '{user}' has a paired device but is not in peer_groups for webapp.{alias}; refused",
                    alias = state.alias,
                    user = device.user
                )
            );
            return Err(unauthorized());
        }
        // Refresh `last_seen_at` at most once per minute per device.
        let now = store::now_millis();
        let stale = device
            .last_seen_at
            .is_none_or(|seen| now - seen >= LAST_SEEN_THROTTLE_MILLIS);
        if stale {
            let store = state.store.lock().await;
            if let Err(err) = store.touch_device_last_seen(&device.id, now) {
                log_server_error(&err.context("webapp: last_seen touch failed"), "auth");
                return Err(internal());
            }
        }
        Ok(AuthDevice {
            device_id: device.id,
            user: device.user,
        })
    }
}

// ── static chat page files ───────────────────────────────────────

async fn static_response(state: &AppState, name: &str) -> Response {
    // The manifest is config-derived, not content: its title comes from
    // `notification_title`, so it is always generated here.
    if name == "manifest.webmanifest" {
        return manifest_response(&state.title);
    }
    match static_asset(name) {
        Some(response) => response,
        None => not_found().await,
    }
}

async fn get_index(State(state): State<AppState>) -> Response {
    static_response(&state, "index.html").await
}

async fn get_app_js(State(state): State<AppState>) -> Response {
    static_response(&state, "app.js").await
}

async fn get_style_css(State(state): State<AppState>) -> Response {
    static_response(&state, "style.css").await
}

async fn get_sw_js(State(state): State<AppState>) -> Response {
    static_response(&state, "sw.js").await
}

async fn get_manifest(State(state): State<AppState>) -> Response {
    static_response(&state, "manifest.webmanifest").await
}

async fn get_icon(State(state): State<AppState>) -> Response {
    static_response(&state, "icon.png").await
}

/// Unauthenticated liveness check for whoever wires up a reverse proxy:
/// `curl http://<host>/<prefix>/api/health`. Reveals nothing else.
async fn get_health() -> Response {
    Json(serde_json::json!({ "status": "ok" })).into_response()
}

async fn not_found() -> Response {
    api_error(StatusCode::NOT_FOUND, "not_found")
}

// ── pairing ──────────────────────────────────────────────────────

#[derive(Deserialize)]
struct PairRequest {
    code: String,
    #[serde(default)]
    device_name: String,
}

#[derive(Serialize)]
struct PairResponse {
    token: String,
    device_id: String,
    user: String,
}

/// Default device name when the form sent none.
const DEFAULT_DEVICE_NAME: &str = "device";

async fn post_pair(
    State(state): State<AppState>,
    ConnectInfo(client): ConnectInfo<SocketAddr>,
    Json(body): Json<PairRequest>,
) -> Response {
    let ip = client.ip();
    if !state.pair_limiter.allows(ip) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_attrs(serde_json::json!({"client": ip.to_string()})),
            "webapp: pairing rate limit reached for this client address; refusing for up to 10 minutes"
        );
        return api_error(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    }
    // Codes are issued in upper case; accept them however they were typed.
    let code = body.code.trim().to_ascii_uppercase();
    let user = {
        let store = state.store.lock().await;
        match store.redeem_pair_code(&pairing::sha256(code.as_bytes()), store::now_millis()) {
            Ok(user) => user,
            Err(err) => {
                log_server_error(&err.context("webapp: pair redemption failed"), "pair");
                return internal();
            }
        }
    };
    let Some(user) = user else {
        note(
            ::zeroclaw_log::Action::Reject,
            serde_json::json!({"client": ip.to_string()}),
            "webapp: pairing failed: the code is unknown, expired (15 min) or already used",
        );
        state.pair_limiter.record_failure(ip);
        return api_error(StatusCode::BAD_REQUEST, "bad_code");
    };
    let name = sanitize_device_name(&body.device_name);
    let token = match pairing::new_device_token() {
        Ok(token) => token,
        Err(err) => {
            log_server_error(&err.context("webapp: token generation failed"), "pair");
            return internal();
        }
    };
    let device_id = {
        let store = state.store.lock().await;
        match store.create_device(&user, &name, &pairing::token_sha256(&token)) {
            Ok(id) => id,
            Err(err) => {
                log_server_error(&err.context("webapp: device insert failed"), "pair");
                return internal();
            }
        }
    };
    state.pair_limiter.record_success(ip);
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
        &format!(
            "webapp.{alias}: device {device_id} ('{name}') paired for user '{user}'",
            alias = state.alias
        )
    );
    Json(PairResponse {
        token,
        device_id,
        user,
    })
    .into_response()
}

/// Device names come from the pairing form: control characters stripped (the
/// saved name reaches the operator's terminal via webapp-devices, so ANSI
/// sequences or embedded newlines must not survive storage), then trimmed,
/// capped at 64 chars on a char boundary, with a fallback for empty input.
fn sanitize_device_name(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return DEFAULT_DEVICE_NAME.to_string();
    }
    trimmed.chars().take(64).collect()
}

// ── identity ─────────────────────────────────────────────────────

#[derive(Serialize)]
struct MeResponse {
    user: String,
    device_id: String,
    max_text_chars: usize,
    /// base64url uncompressed P-256 point: the browser's applicationServerKey.
    vapid_public_key: String,
    /// Configured app title: the PWA applies it to the tab title and header.
    title: String,
}

async fn get_me(State(state): State<AppState>, auth: AuthDevice) -> Response {
    let vapid_public_key = {
        let mut store = state.store.lock().await;
        match push::vapid(&mut store) {
            Ok(vapid) => vapid.public_key_b64,
            Err(err) => {
                log_server_error(&err.context("webapp: VAPID key failed"), "me");
                return internal();
            }
        }
    };
    Json(MeResponse {
        user: auth.user,
        device_id: auth.device_id,
        max_text_chars: MAX_TEXT_CHARS,
        vapid_public_key,
        title: state.title.clone(),
    })
    .into_response()
}

// ── messages ─────────────────────────────────────────────────────

#[derive(Deserialize)]
struct PostMessagesRequest {
    client_msg_id: String,
    text: String,
}

#[derive(Serialize)]
struct MessageIdResponse {
    id: i64,
}

async fn post_messages(
    State(state): State<AppState>,
    auth: AuthDevice,
    Json(body): Json<PostMessagesRequest>,
) -> Response {
    let client_msg_id = body.client_msg_id.trim();
    if client_msg_id.is_empty() || client_msg_id.len() > MAX_CLIENT_MSG_ID_LEN {
        return api_error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    if body.text.is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    if body.text.chars().count() > MAX_TEXT_CHARS {
        return api_error(StatusCode::BAD_REQUEST, "message_too_long");
    }
    let (id, created) = {
        let mut store = state.store.lock().await;
        match store.insert_inbound_message(&auth.user, &body.text, client_msg_id) {
            Ok(result) => result,
            Err(err) => {
                log_server_error(&err.context("webapp: inbound insert failed"), "messages");
                return internal();
            }
        }
    };
    state.notify.notify_waiters();
    if !created {
        // Idempotent replay: the row exists, and the agent must not see the
        // message twice. A previous attempt may have committed the row and
        // then failed to publish, so complete history here too.
        if let Some(resp) = publish_history(&state, &auth.user, id).await {
            return resp;
        }
        note(
            ::zeroclaw_log::Action::Skip,
            serde_json::json!({"message_id": id, "user": auth.user}),
            "webapp: repeated send of an already stored message; not passed on again",
        );
        return Json(MessageIdResponse { id }).into_response();
    }
    let Some(tx) = state.tx.clone() else {
        // No orchestrator attached: the message is stored for history but
        // cannot be delivered. Publish it so the history view still shows it.
        if let Some(resp) = publish_history(&state, &auth.user, id).await {
            return resp;
        }
        return api_error(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    };
    let msg = ChannelMessage {
        id: id.to_string(),
        sender: auth.user.clone(),
        platform_sender_id: Some(auth.user.clone()),
        reply_target: auth.user.clone(),
        content: body.text.clone(),
        channel: "webapp".to_string(),
        channel_alias: Some(state.alias.clone()),
        timestamp: u64::try_from(store::now_millis() / 1000).unwrap_or(0),
        ..Default::default()
    };
    if tx.send(msg).await.is_err() {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(serde_json::json!({"message_id": id, "user": auth.user})),
            "webapp: message stored but the agent is not accepting messages (shutting down?)"
        );
        // The row is committed but the agent never saw it: drop it so a
        // retry under the same client_msg_id re-sends instead of replaying
        // a success that never happened. Nothing was published, so open
        // clients never saw a message that no longer exists.
        let mut store = state.store.lock().await;
        if let Err(err) = store.delete_inbound_message(id) {
            log_server_error(
                &err.context("webapp: failed-send cleanup failed"),
                "messages",
            );
        }
        return api_error(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    }
    // Handoff succeeded: publish now, so live clients never see a message
    // that cleanup could delete again. A publish failure surfaces as a 500:
    // the row stays stored but unpublished, and a retry under the same
    // client_msg_id completes it without sending to the agent twice.
    if let Some(resp) = publish_history(&state, &auth.user, id).await {
        return resp;
    }
    note(
        ::zeroclaw_log::Action::Inbound,
        serde_json::json!({
            "message_id": id,
            "user": auth.user,
            "device_id": auth.device_id,
            "chars": body.text.chars().count(),
        }),
        &format!("webapp: message {id} received from '{}'", auth.user),
    );
    Json(MessageIdResponse { id }).into_response()
}

// ── sync ─────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct SyncQuery {
    after: Option<i64>,
    limit: Option<i64>,
}

const SYNC_DEFAULT_LIMIT: i64 = 200;
const SYNC_MAX_LIMIT: i64 = 500;

async fn get_sync(
    State(state): State<AppState>,
    auth: AuthDevice,
    Query(q): Query<SyncQuery>,
) -> Response {
    let after = q.after.unwrap_or(0);
    let limit = q
        .limit
        .unwrap_or(SYNC_DEFAULT_LIMIT)
        .clamp(1, SYNC_MAX_LIMIT);
    let fetched = {
        let store = state.store.lock().await;
        store
            .sync_events(&auth.user, after, limit)
            .and_then(|events| -> anyhow::Result<_> {
                let latest = store.latest_seq(&auth.user)?;
                // Delivery starts each message's retention clock: every
                // message in this batch has now been handed to a client.
                let ids: Vec<i64> = events.iter().map(|event| event.message_id).collect();
                store.mark_messages_seen(&ids)?;
                Ok((events, latest))
            })
    };
    let (events, latest) = match fetched {
        Ok(value) => value,
        Err(err) => {
            log_server_error(&err.context("webapp: sync failed"), "sync");
            return internal();
        }
    };
    let payload: Vec<serde_json::Value> = events.iter().map(sync_event_json).collect();
    Json(serde_json::json!({ "events": payload, "latest": latest })).into_response()
}

/// One sync/SSE event object: the event envelope plus its message.
fn sync_event_json(event: &store::SyncEvent) -> serde_json::Value {
    serde_json::json!({
        "seq": event.seq,
        "kind": event.kind,
        "message": {
            "id": event.message_id,
            "direction": event.direction,
            "body": event.body,
            "reaction": event.reaction,
            "created_at": event.created_at,
        },
    })
}

// ── SSE stream ───────────────────────────────────────────────────

#[derive(Deserialize)]
struct StreamQuery {
    after: Option<i64>,
}

async fn get_stream(
    State(state): State<AppState>,
    auth: AuthDevice,
    Query(q): Query<StreamQuery>,
) -> Response {
    let after = q.after.unwrap_or(0);
    let (event_tx, event_rx) = mpsc::channel::<Event>(64);
    let driver_state = state.clone();
    let driver_device = auth.device_id.clone();
    // Logs the stream's lifetime; the guard fires however the driver ends.
    let guard = StreamGuard {
        device_id: auth.device_id.clone(),
        opened: std::time::Instant::now(),
    };
    note(
        ::zeroclaw_log::Action::Connect,
        serde_json::json!({"user": auth.user, "device_id": auth.device_id, "after": after}),
        "webapp: live-update stream opened",
    );
    // The driver ends as soon as the response stream is dropped (client
    // gone), even while idle.
    zeroclaw_spawn::spawn!(async move {
        let _guard = guard;
        sse_driver(driver_state, driver_device, after, event_tx).await;
    });
    let mut response = Sse::new(EventStream { rx: event_rx })
        .keep_alive(
            KeepAlive::default()
                .interval(std::time::Duration::from_secs(SSE_PING_INTERVAL_SECS))
                .text("ping"),
        )
        .into_response();
    // nginx buffers proxied responses by default, which would hold events
    // back until the buffer fills; this header turns that off per response.
    response
        .headers_mut()
        .insert("x-accel-buffering", header::HeaderValue::from_static("no"));
    response
}

/// Logs one open stream's lifetime: opened when the driver starts, closed
/// on drop however the driver ends.
struct StreamGuard {
    device_id: String,
    opened: std::time::Instant,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        note(
            ::zeroclaw_log::Action::Disconnect,
            serde_json::json!({
                "device_id": self.device_id,
                "open_secs": self.opened.elapsed().as_secs(),
            }),
            "webapp: live-update stream closed",
        );
    }
}

/// Re-run what [`AuthDevice`] checked at request time, for streams that
/// authenticate once and then live for hours: the device must still be
/// active and its user still allowed. `None` ends the stream.
async fn device_still_allowed(state: &AppState, device_id: &str) -> Option<String> {
    let device = {
        let store = state.store.lock().await;
        match store.active_device_by_id(device_id) {
            Ok(Some(device)) => device,
            Ok(None) => {
                note(
                    ::zeroclaw_log::Action::Reject,
                    serde_json::json!({"device_id": device_id}),
                    "webapp: live-update stream ended; device was revoked or signed out",
                );
                return None;
            }
            Err(err) => {
                log_server_error(
                    &err.context("webapp: stream device recheck failed"),
                    "stream",
                );
                return None;
            }
        }
    };
    let peers = (state.peer_resolver)();
    if !crate::allowlist::is_user_allowed(&peers, &device.user, crate::allowlist::Match::Sensitive)
    {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_attrs(serde_json::json!({"user": device.user, "device_id": device.id})),
            &format!(
                "webapp.{alias}: live-update stream ended; user '{user}' left peer_groups for webapp.{alias}",
                alias = state.alias,
                user = device.user
            )
        );
        return None;
    }
    Some(device.user)
}

/// Feed one open stream: deliver everything newer than `after`, then wake on
/// in-process writes or the 1 s poll tick — the tick is what notices rows
/// written by another process (`zeroclaw channel send` from a script).
async fn sse_driver(
    state: AppState,
    device_id: String,
    mut after: i64,
    event_tx: mpsc::Sender<Event>,
) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        // Streams authenticate once, so every iteration re-runs what the
        // request-time extractor checks: revocation or peer removal ends
        // the stream instead of leaving it feeding a lost device.
        let Some(user) = device_still_allowed(&state, &device_id).await else {
            return;
        };
        let batch = {
            let store = state.store.lock().await;
            store.sync_events(&user, after, SYNC_MAX_LIMIT)
        };
        match batch {
            Ok(events) if events.is_empty() => {
                // Nothing yet: wait for a wake or the next tick.
                tokio::select! {
                    _ = ticker.tick() => {}
                    _ = state.notify.notified() => {}
                    () = state.cancel.cancelled() => return, // shutdown
                    () = event_tx.closed() => return, // client gone
                }
            }
            Ok(events) => {
                // Delivery starts each message's retention clock. If the
                // anchor write fails, drop the stream: the client reconnects
                // and redelivers whatever its own seq never acknowledged.
                let ids: Vec<i64> = events.iter().map(|event| event.message_id).collect();
                let marked = {
                    let store = state.store.lock().await;
                    store.mark_messages_seen(&ids)
                };
                if let Err(err) = marked {
                    log_server_error(
                        &err.context("webapp: stream first-seen marking failed"),
                        "stream",
                    );
                    return;
                }
                for event in events {
                    after = event.seq;
                    let payload = serde_json::to_string(&sync_event_json(&event))
                        .unwrap_or_else(|_| "{}".to_string());
                    let sse = Event::default().id(event.seq.to_string()).data(payload);
                    // A browser that stops reading can park this batch inside
                    // the bounded queue; revocation must still end the stream,
                    // so re-check access while waiting to send instead of only
                    // between batches.
                    let sending = event_tx.send(sse);
                    tokio::pin!(sending);
                    loop {
                        tokio::select! {
                            res = &mut sending => {
                                if res.is_err() {
                                    return; // client gone
                                }
                                break;
                            }
                            _ = ticker.tick() => {
                                if device_still_allowed(&state, &device_id).await.is_none() {
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            Err(err) => {
                log_server_error(&err.context("webapp: stream poll failed"), "stream");
                return;
            }
        }
    }
}

/// A [`Stream`] over an mpsc receiver of SSE events. Hand-rolled so the
/// channel needs no stream-adapter dependency.
struct EventStream {
    rx: mpsc::Receiver<Event>,
}

impl Stream for EventStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // EventStream is Unpin (mpsc::Receiver is Unpin), so get_mut is safe.
        let this = self.get_mut();
        match this.rx.poll_recv(cx) {
            Poll::Ready(Some(event)) => Poll::Ready(Some(Ok(event))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Unpin for EventStream {}

// ── retention setting ────────────────────────────────────────────

#[derive(Serialize)]
struct RetentionResponse {
    hours: i64,
}

#[derive(Deserialize)]
struct RetentionBody {
    hours: i64,
}

/// The channel's current message-retention window, in hours.
async fn get_retention(State(state): State<AppState>, _auth: AuthDevice) -> Response {
    let hours = {
        let store = state.store.lock().await;
        match store.retention_hours() {
            Ok(hours) => hours,
            Err(err) => {
                log_server_error(&err.context("webapp: retention read failed"), "retention");
                return internal();
            }
        }
    };
    Json(RetentionResponse { hours }).into_response()
}

/// Sets the retention window. The server enforces the bounds (1..=168
/// hours) by clamping rather than rejecting: an out-of-range request still
/// gets a working setting, and the response echoes the effective value.
async fn put_retention(
    State(state): State<AppState>,
    _auth: AuthDevice,
    Json(body): Json<RetentionBody>,
) -> Response {
    let hours = store::clamp_retention_hours(body.hours);
    {
        let mut store = state.store.lock().await;
        if let Err(err) = store.set_retention_hours(hours) {
            log_server_error(&err.context("webapp: retention write failed"), "retention");
            return internal();
        }
        // A narrowed window must take effect now, not at the next sweep
        // tick: prune with the value just written so the next sync already
        // reflects the change instead of waiting for a restart.
        if let Err(err) = store.retain() {
            log_server_error(&err.context("webapp: retention prune failed"), "retention");
        }
    }
    note(
        ::zeroclaw_log::Action::Note,
        serde_json::json!({"hours": hours}),
        "webapp: retention window updated",
    );
    Json(RetentionResponse { hours }).into_response()
}

// ── logout ───────────────────────────────────────────────────────

async fn post_logout(State(state): State<AppState>, auth: AuthDevice) -> Response {
    // Revocation blocks new requests; an open stream can finish its
    // current batch before it checks access again.
    let store = state.store.lock().await;
    if let Err(err) = store.revoke_device(&auth.device_id) {
        log_server_error(&err.context("webapp: logout revoke failed"), "logout");
        return internal();
    }
    StatusCode::NO_CONTENT.into_response()
}

// ── push subscriptions ───────────────────────────────────────────

#[derive(Deserialize)]
struct PushSubscriptionBody {
    endpoint: String,
    keys: PushKeysBody,
}

#[derive(Deserialize)]
struct PushKeysBody {
    #[serde(rename = "p256dh")]
    p256dh: String,
    auth: String,
}

/// Stores the browser's `PushSubscription.toJSON()`, replacing any previous
/// subscription for this device. The endpoint must be https (design §6.4).
async fn post_push_subscription(
    State(state): State<AppState>,
    auth: AuthDevice,
    Json(body): Json<PushSubscriptionBody>,
) -> Response {
    if !body.endpoint.starts_with("https://") {
        return api_error(StatusCode::BAD_REQUEST, "https_endpoint_required");
    }
    let (p256dh, auth_secret) =
        match push::decode_subscription_keys(&body.keys.p256dh, &body.keys.auth) {
            Some(keys) => keys,
            None => return api_error(StatusCode::BAD_REQUEST, "invalid_keys"),
        };
    let store = state.store.lock().await;
    if let Err(err) =
        store.replace_push_subscription(&auth.device_id, &body.endpoint, &p256dh, &auth_secret)
    {
        log_server_error(
            &err.context("webapp: push subscription store failed"),
            "push-subscribe",
        );
        return internal();
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn delete_push_subscription(State(state): State<AppState>, auth: AuthDevice) -> Response {
    let store = state.store.lock().await;
    if let Err(err) = store.delete_push_subscription(&auth.device_id) {
        log_server_error(
            &err.context("webapp: push subscription delete failed"),
            "push-unsubscribe",
        );
        return internal();
    }
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {

    use std::time::Duration;

    use tempfile::TempDir;
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    use super::*;

    /// Distinctive configured title for the test router: `/api/me` and the
    /// generated manifest must echo it.
    const TEST_TITLE: &str = "Test Channel Title";

    /// A running server on an ephemeral loopback port, plus the handles the
    /// tests need to seed state and observe forwarded messages.
    struct TestServer {
        base: String,
        db_path: std::path::PathBuf,
        peers: Arc<std::sync::Mutex<Vec<String>>>,
        rx: Option<mpsc::Receiver<ChannelMessage>>,
        _dir: TempDir,
        cancel: CancellationToken,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.cancel.cancel();
        }
    }

    impl TestServer {
        /// A fresh store handle on the same database — the way another
        /// process would touch it.
        fn store(&self) -> store::Store {
            store::Store::open(&self.db_path).expect("store opens")
        }

        fn url(&self, path: &str) -> String {
            format!("{}{}", self.base, path)
        }

        /// Pair a device directly through the store; returns its token.
        fn seed_device(&self, user: &str) -> String {
            let token = pairing::new_device_token().expect("token");
            let s = self.store();
            s.create_device(user, "test device", &pairing::token_sha256(&token))
                .expect("device created");
            token
        }
    }

    async fn spawn_server(peers: Vec<String>) -> TestServer {
        let dir = TempDir::new().expect("tempdir");
        let db_path = store::Store::db_path(dir.path(), "test");
        let (tx, rx) = mpsc::channel(16);
        let peers = Arc::new(std::sync::Mutex::new(peers));
        let cancel = CancellationToken::new();
        let state = AppState {
            alias: "test".to_string(),
            title: TEST_TITLE.to_string(),
            store: Arc::new(Mutex::new(
                store::Store::open(&db_path).expect("store opens"),
            )),
            tx: Some(tx),
            peer_resolver: {
                let peers = Arc::clone(&peers);
                Arc::new(move || peers.lock().expect("peers lock").clone())
            },
            notify: Arc::new(Notify::new()),
            pair_limiter: Arc::new(pairing::PairRateLimiter::new()),
            cancel: cancel.clone(),
        };
        let router = build_router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("local addr"));
        let task_cancel = cancel.clone();
        zeroclaw_spawn::spawn!(async move {
            crate::webapp::serve::serve(listener, router, task_cancel)
                .await
                .ok();
        });
        TestServer {
            base,
            db_path,
            peers,
            rx: Some(rx),
            _dir: dir,
            cancel,
        }
    }

    fn assert_security_headers(res: &reqwest::Response) {
        let headers = res.headers();
        let csp = headers
            .get(axum::http::header::CONTENT_SECURITY_POLICY)
            .expect("CSP header")
            .to_str()
            .expect("CSP utf8");
        assert!(csp.contains("default-src 'self'"), "{csp}");
        assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
        assert_eq!(
            headers
                .get(axum::http::header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            headers
                .get(axum::http::header::REFERRER_POLICY)
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        // Same-origin only: no CORS headers anywhere.
        assert!(headers.get("access-control-allow-origin").is_none());
        assert!(headers.get("access-control-allow-credentials").is_none());
    }

    #[tokio::test]
    async fn protected_routes_reject_missing_token() {
        let srv = spawn_server(vec!["alex".to_string()]).await;
        let client = reqwest::Client::new();
        for route in ["/api/me", "/api/sync", "/api/stream", "/api/retention"] {
            let res = client.get(srv.url(route)).send().await.expect("get");
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{route}");
            let body: serde_json::Value = res.json().await.expect("json");
            assert_eq!(body["error"], "unauthorized", "{route}");
        }
        for route in ["/api/messages", "/api/logout"] {
            let res = client
                .post(srv.url(route))
                .json(&serde_json::json!({}))
                .send()
                .await
                .expect("post");
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{route}");
        }
        for route in ["/api/retention"] {
            let res = client
                .put(srv.url(route))
                .json(&serde_json::json!({ "hours": 24 }))
                .send()
                .await
                .expect("put");
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{route}");
        }
    }

    #[tokio::test]
    async fn manifest_is_generated_with_the_configured_title() {
        // The manifest is templated from config, never served from disk or
        // the embedded copy, so the configured title reaches the install.
        let srv = spawn_server(vec!["alex".to_string()]).await;
        let res = reqwest::Client::new()
            .get(srv.url("/manifest.webmanifest"))
            .send()
            .await
            .expect("get");
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .expect("content type"),
            "application/manifest+json"
        );
        let body: serde_json::Value = res.json().await.expect("json");
        assert_eq!(body["name"], TEST_TITLE);
        assert_eq!(body["short_name"], TEST_TITLE);
        assert_eq!(body["icons"][0]["src"], "icon.png");
    }

    #[tokio::test]
    async fn retention_endpoint_round_trip_and_bounds() {
        let srv = spawn_server(vec!["alex".to_string()]).await;
        let token = srv.seed_device("alex");
        let client = reqwest::Client::new();
        // Unset: the documented default.
        let res = client
            .get(srv.url("/api/retention"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("get");
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value = res.json().await.expect("json");
        assert_eq!(body["hours"], 24);
        // PUT applies immediately and the next GET confirms it.
        let res = client
            .put(srv.url("/api/retention"))
            .bearer_auth(&token)
            .json(&serde_json::json!({ "hours": 72 }))
            .send()
            .await
            .expect("put");
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value = res.json().await.expect("json");
        assert_eq!(body["hours"], 72);
        let res = client
            .get(srv.url("/api/retention"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("get");
        let body: serde_json::Value = res.json().await.expect("json");
        assert_eq!(body["hours"], 72);
        // Out-of-range values clamp to the bounds instead of failing.
        let res = client
            .put(srv.url("/api/retention"))
            .bearer_auth(&token)
            .json(&serde_json::json!({ "hours": 9999 }))
            .send()
            .await
            .expect("put high");
        let body: serde_json::Value = res.json().await.expect("json");
        assert_eq!(body["hours"], 168);
        let res = client
            .put(srv.url("/api/retention"))
            .bearer_auth(&token)
            .json(&serde_json::json!({ "hours": 0 }))
            .send()
            .await
            .expect("put low");
        let body: serde_json::Value = res.json().await.expect("json");
        assert_eq!(body["hours"], 1);
    }

    #[tokio::test]
    async fn put_retention_prunes_immediately_with_the_new_window() {
        let srv = spawn_server(vec!["alex".to_string()]).await;
        let token = srv.seed_device("alex");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("epoch")
            .as_millis() as i64;
        {
            let conn = rusqlite::Connection::open(&srv.db_path).expect("open db");
            conn.execute(
                "INSERT INTO messages (user, direction, body, client_msg_id, created_at, first_seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    "alex",
                    "in",
                    "old",
                    "c-old",
                    now - 2 * 3_600_000,
                    now - 2 * 3_600_000
                ],
            )
            .expect("insert expired");
            conn.execute(
                "INSERT INTO messages (user, direction, body, client_msg_id, created_at, first_seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params!["alex", "in", "fresh", "c-fresh", now, now],
            )
            .expect("insert fresh");
        }
        let res = reqwest::Client::new()
            .put(srv.url("/api/retention"))
            .bearer_auth(&token)
            .json(&serde_json::json!({ "hours": 1 }))
            .send()
            .await
            .expect("put");
        assert_eq!(res.status(), StatusCode::OK);
        // The PUT itself must prune: without the in-handler retain() an
        // expired row survived until the next sweep tick or restart.
        let conn = rusqlite::Connection::open(&srv.db_path).expect("reopen db");
        let expired: i64 = conn
            .query_row(
                "SELECT count(*) FROM messages WHERE client_msg_id = ?1",
                rusqlite::params!["c-old"],
                |row| row.get(0),
            )
            .expect("count expired");
        let fresh: i64 = conn
            .query_row(
                "SELECT count(*) FROM messages WHERE client_msg_id = ?1",
                rusqlite::params!["c-fresh"],
                |row| row.get(0),
            )
            .expect("count fresh");
        assert_eq!(expired, 0);
        assert_eq!(fresh, 1);
    }

    #[tokio::test]
    async fn revoked_token_is_rejected() {
        let srv = spawn_server(vec!["alex".to_string()]).await;
        let token = srv.seed_device("alex");
        {
            let s = srv.store();
            let devices = s.list_devices().expect("list");
            s.revoke_device(&devices[0].id).expect("revoke");
        }
        let res = reqwest::Client::new()
            .get(srv.url("/api/me"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("get");
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn removing_user_from_peers_locks_out_immediately() {
        let srv = spawn_server(vec!["alex".to_string()]).await;
        let token = srv.seed_device("bob");
        let client = reqwest::Client::new();
        let res = client
            .get(srv.url("/api/me"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("get");
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // Adding bob to the allowlist takes effect on the next request —
        // no restart, no cache.
        srv.peers.lock().expect("peers").push("bob".to_string());
        let res = client
            .get(srv.url("/api/me"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("get");
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value = res.json().await.expect("json");
        assert_eq!(body["user"], "bob");
    }

    #[tokio::test]
    async fn pair_flow_issues_a_working_token() {
        let srv = spawn_server(vec!["alex".to_string()]).await;
        let code = pairing::generate_code().expect("code");
        {
            let s = srv.store();
            s.insert_pair_code(
                &pairing::sha256(code.as_bytes()),
                "alex",
                store::now_millis() + 60_000,
            )
            .expect("insert code");
        }
        let client = reqwest::Client::new();
        let res = client
            .post(srv.url("/api/pair"))
            .json(&serde_json::json!({"code": code, "device_name": "Pixel 8"}))
            .send()
            .await
            .expect("pair");
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value = res.json().await.expect("json");
        assert_eq!(body["user"], "alex");
        let token = body["token"].as_str().expect("token").to_string();
        let device_id = body["device_id"].as_str().expect("device_id").to_string();

        let me = client
            .get(srv.url("/api/me"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("me");
        assert_eq!(me.status(), StatusCode::OK);
        let me_body: serde_json::Value = me.json().await.expect("json");
        assert_eq!(me_body["user"], "alex");
        assert_eq!(me_body["device_id"], device_id);
        assert_eq!(me_body["title"], TEST_TITLE);

        // The code is single use.
        let replay = client
            .post(srv.url("/api/pair"))
            .json(&serde_json::json!({"code": code, "device_name": "again"}))
            .send()
            .await
            .expect("replay");
        assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
        let replay_body: serde_json::Value = replay.json().await.expect("json");
        assert_eq!(replay_body["error"], "bad_code");

        // An unknown code fails the same way.
        let wrong = client
            .post(srv.url("/api/pair"))
            .json(&serde_json::json!({"code": "ZZZZZZZZZZ", "device_name": "x"}))
            .send()
            .await
            .expect("wrong");
        assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn messages_forward_once_and_dedupe_on_client_msg_id() {
        let mut srv = spawn_server(vec!["alex".to_string()]).await;
        let token = srv.seed_device("alex");
        let client = reqwest::Client::new();
        let body = serde_json::json!({"client_msg_id": "abc-123", "text": "hello"});

        let res = client
            .post(srv.url("/api/messages"))
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
            .expect("post");
        assert_eq!(res.status(), StatusCode::OK);
        let res_body: serde_json::Value = res.json().await.expect("json");
        let id = res_body["id"].as_i64().expect("message id");

        let mut rx = srv.rx.take().expect("rx taken");
        let msg = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("forwarded in time")
            .expect("channel still open");
        assert_eq!(msg.id, id.to_string());
        assert_eq!(msg.sender, "alex");
        assert_eq!(msg.platform_sender_id.as_deref(), Some("alex"));
        assert_eq!(msg.reply_target, "alex");
        assert_eq!(msg.content, "hello");
        assert_eq!(msg.channel, "webapp");
        assert_eq!(msg.channel_alias.as_deref(), Some("test"));

        // A repeat of the same client_msg_id returns the stored id and must
        // not reach the agent again.
        let replay = client
            .post(srv.url("/api/messages"))
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
            .expect("replay");
        assert_eq!(replay.status(), StatusCode::OK);
        let replay_body: serde_json::Value = replay.json().await.expect("json");
        assert_eq!(replay_body["id"], id);
        assert!(rx.try_recv().is_err(), "replay must not re-forward");

        // Oversized text is refused.
        let long = client
            .post(srv.url("/api/messages"))
            .bearer_auth(&token)
            .json(&serde_json::json!({
                "client_msg_id": "long-1",
                "text": "x".repeat(MAX_TEXT_CHARS + 1),
            }))
            .send()
            .await
            .expect("long");
        assert_eq!(long.status(), StatusCode::BAD_REQUEST);
        let long_body: serde_json::Value = long.json().await.expect("json");
        assert_eq!(long_body["error"], "message_too_long");
    }

    #[tokio::test]
    async fn users_only_see_their_own_history() {
        let srv = spawn_server(vec!["alex".to_string(), "bob".to_string()]).await;
        let alex_token = srv.seed_device("alex");
        let bob_id = {
            let mut s = srv.store();
            let (id, _) = s
                .insert_inbound_message("bob", "secret for bob", "bob-1")
                .expect("bob message");
            s.publish_inbound_message("bob", id).expect("publish");
            id
        };
        // Bob reads his own message back before Alex proves he cannot.
        let bob_token = srv.seed_device("bob");
        let res = reqwest::Client::new()
            .get(srv.url("/api/sync?after=0"))
            .bearer_auth(&bob_token)
            .send()
            .await
            .expect("sync");
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value = res.json().await.expect("json");
        let events = body["events"].as_array().expect("array");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["message"]["id"], bob_id);
        let res = reqwest::Client::new()
            .get(srv.url("/api/sync?after=0"))
            .bearer_auth(&alex_token)
            .send()
            .await
            .expect("sync");
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value = res.json().await.expect("json");
        assert_eq!(body["events"].as_array().expect("array").len(), 0);
    }

    #[tokio::test]
    async fn pwa_shell_assets_serve_with_sw_headers() {
        let srv = spawn_server(vec!["alex".to_string()]).await;
        let client = reqwest::Client::new();

        let sw = client.get(srv.url("/sw.js")).send().await.expect("sw");
        assert_eq!(sw.status(), StatusCode::OK);
        assert_eq!(
            sw.headers()
                .get("service-worker-allowed")
                .expect("sw allowed"),
            "/"
        );
        let icon = client.get(srv.url("/icon.png")).send().await.expect("icon");
        assert_eq!(icon.status(), StatusCode::OK);
        assert_eq!(
            icon.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .expect("type"),
            "image/png"
        );
    }

    #[tokio::test]
    async fn security_headers_present_and_no_cors() {
        let srv = spawn_server(vec!["alex".to_string()]).await;
        let client = reqwest::Client::new();

        let index = client.get(srv.url("/")).send().await.expect("index");
        assert_eq!(index.status(), StatusCode::OK);
        assert_security_headers(&index);
        // Cache-Control: no-store applies to /api/* only.
        assert!(
            index
                .headers()
                .get(axum::http::header::CACHE_CONTROL)
                .is_none()
        );

        let api = client.get(srv.url("/api/me")).send().await.expect("api");
        assert_security_headers(&api);
        assert_eq!(
            api.headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
    }

    #[tokio::test]
    async fn stream_delivers_events_written_by_another_store_handle() {
        let srv = spawn_server(vec!["alex".to_string()]).await;
        let token = srv.seed_device("alex");
        let mut res = reqwest::Client::new()
            .get(srv.url("/api/stream?after=0"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("stream");
        assert_eq!(res.status(), StatusCode::OK);
        assert!(
            res.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .starts_with("text/event-stream")
        );

        // A separate connection writes the row, like another process would.
        {
            let mut other = srv.store();
            let (id, _) = other
                .insert_inbound_message("alex", "cross-process", "xp-1")
                .expect("insert");
            other.publish_inbound_message("alex", id).expect("publish");
        }

        let mut received = String::new();
        let delivered = tokio::time::timeout(Duration::from_secs(2), async {
            while !received.contains("cross-process") {
                match res.chunk().await.expect("chunk read") {
                    Some(bytes) => received.push_str(&String::from_utf8_lossy(&bytes)),
                    None => panic!("stream closed before delivering the event"),
                }
            }
        })
        .await;
        assert!(delivered.is_ok(), "event not delivered within 2 s");
    }

    /// Proxies must not buffer the stream: nginx holds proxied responses by
    /// default, which would delay events until the buffer fills.
    #[tokio::test]
    async fn stream_marks_itself_unbuffered_for_proxies() {
        let srv = spawn_server(vec!["alex".to_string()]).await;
        let token = srv.seed_device("alex");
        let res = reqwest::Client::new()
            .get(srv.url("/api/stream?after=0"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("stream");
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()
                .get("x-accel-buffering")
                .and_then(|v| v.to_str().ok()),
            Some("no"),
            "nginx must not buffer the stream"
        );
    }

    #[tokio::test]
    async fn pairing_codes_are_accepted_in_any_case() {
        let srv = spawn_server(vec!["alex".to_string()]).await;
        let code = pairing::generate_code().expect("code");
        srv.store()
            .insert_pair_code(
                &pairing::sha256(code.as_bytes()),
                "alex",
                store::now_millis() + 60_000,
            )
            .expect("insert code");
        let res = reqwest::Client::new()
            .post(srv.url("/api/pair"))
            .json(&serde_json::json!({"code": format!(" {} ", code.to_lowercase())}))
            .send()
            .await
            .expect("pair");
        assert_eq!(res.status(), StatusCode::OK);
    }

    /// Open a stream, cut the device off with `cutoff`, then write an
    /// outbound message: the stream must end before delivering it.
    async fn stream_cuts_off_without_delivering(
        srv: &TestServer,
        token: &str,
        cutoff: fn(&TestServer),
    ) {
        let mut res = reqwest::Client::new()
            .get(srv.url("/api/stream?after=0"))
            .bearer_auth(token)
            .send()
            .await
            .expect("stream");
        assert_eq!(res.status(), StatusCode::OK);
        // Let the driver settle into its idle loop first, so the cutoff
        // lands on a mid-stream re-check rather than the very first one.
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        cutoff(srv);
        // Then wait past one poll tick so the re-check has definitely run.
        tokio::time::sleep(Duration::from_millis(1_300)).await;
        {
            let mut other = srv.store();
            let (id, _) = other
                .insert_inbound_message("alex", "must-not-arrive", "cut-1")
                .expect("insert");
            // Publish so the stream had something deliverable to cut off.
            other.publish_inbound_message("alex", id).expect("publish");
        }
        let mut received = String::new();
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(bytes) = res.chunk().await.expect("chunk read") {
                received.push_str(&String::from_utf8_lossy(&bytes));
            }
        })
        .await;
        assert!(closed.is_ok(), "stream should end after the cutoff");
        assert!(
            !received.contains("must-not-arrive"),
            "a cut-off stream must not deliver: {received}"
        );
    }

    #[test]
    fn sanitize_device_name_strips_control_characters() {
        assert_eq!(sanitize_device_name("ok\u{1b}[31m"), "ok[31m");
        assert_eq!(sanitize_device_name("a\nb"), "ab");
        assert_eq!(sanitize_device_name("\u{1b}"), DEFAULT_DEVICE_NAME);
    }

    #[tokio::test]
    async fn stream_ends_when_the_device_is_revoked() {
        let srv = spawn_server(vec!["alex".to_string()]).await;
        let token = srv.seed_device("alex");
        stream_cuts_off_without_delivering(&srv, &token, |srv| {
            let s = srv.store();
            let devices = s.list_devices().expect("list");
            s.revoke_device(&devices[0].id).expect("revoke");
        })
        .await;
    }

    #[tokio::test]
    async fn stream_ends_when_the_peer_is_removed() {
        let srv = spawn_server(vec!["alex".to_string()]).await;
        let token = srv.seed_device("alex");
        stream_cuts_off_without_delivering(&srv, &token, |srv| {
            srv.peers.lock().expect("peers").clear();
        })
        .await;
    }
}
