//! The `webapp` channel: a private web chat served by the daemon itself on
//! its own port. Plain HTTP only: terminate TLS at a reverse proxy, or stay
//! on a network you trust, rather than carrying crypto here.
//!
//! Layout:
//! - [`store`]: SQLite schema and every query (no SQL elsewhere)
//! - [`http`]: axum router, handlers, auth extractor, SSE
//! - [`serve`]: plain-HTTP accept loop
//! - [`pairing`]: one-time codes, device tokens, rate limiting
//! - [`push`]: VAPID keys, RFC 8291 payload encryption, delivery
//! - `static/`: the embedded PWA files

pub mod cli;
pub mod http;
pub mod pairing;
pub mod push;
pub mod serve;
pub mod store;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use axum::body::Body;
use axum::response::Response;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use zeroclaw_api::channel::{Channel, ChannelMessage, SendMessage};
use zeroclaw_config::schema::{Config, WebAppConfig};

/// Longest reaction emoji accepted (bytes, not chars).
const MAX_REACTION_BYTES: usize = 16;

/// How often the retention sweep reruns after startup. Kept short on
/// purpose: windows can be as small as an hour, and a daily tick would
/// leave expired rows on screen for most of a day between restarts.
const RETENTION_INTERVAL_SECS: u64 = 5 * 60;

/// First 120 chars of `text`, cut on a char boundary, `…` if cut (design
/// §6.8 push payload).
fn preview_text(text: &str) -> String {
    let mut out = String::new();
    for (count, ch) in text.chars().enumerate() {
        if count == 120 {
            out.push('…');
            return out;
        }
        out.push(ch);
    }
    out
}

// ── Embedded PWA assets ──────────────────────────────────────────

const INDEX_HTML: &str = include_str!("static/index.html");
const APP_JS: &str = include_str!("static/app.js");
const STYLE_CSS: &str = include_str!("static/style.css");
const SW_JS: &str = include_str!("static/sw.js");
const ICON_PNG: &[u8] = include_bytes!("static/icon.png");

/// The fixed list of served file names: nothing outside this list is ever
/// looked up, so a crafted path cannot escape the embedded set.
const STATIC_FILES: [&str; 5] = ["index.html", "app.js", "style.css", "sw.js", "icon.png"];

fn content_type(name: &str) -> &'static str {
    match name {
        "index.html" => "text/html; charset=utf-8",
        "app.js" => "text/javascript",
        "style.css" => "text/css",
        "sw.js" => "text/javascript",
        "icon.png" => "image/png",
        _ => "application/octet-stream",
    }
}

/// Serve one static chat page file from the embedded copy. `None` when the
/// name is unknown.
pub(crate) fn static_asset(name: &str) -> Option<Response> {
    if !STATIC_FILES.contains(&name) {
        return None;
    }
    let body: Vec<u8> = match name {
        "index.html" => INDEX_HTML.as_bytes().to_vec(),
        "app.js" => APP_JS.as_bytes().to_vec(),
        "style.css" => STYLE_CSS.as_bytes().to_vec(),
        "sw.js" => SW_JS.as_bytes().to_vec(),
        "icon.png" => ICON_PNG.to_vec(),
        _ => return None,
    };
    let mut builder =
        Response::builder().header(axum::http::header::CONTENT_TYPE, content_type(name));
    if name == "sw.js" {
        // Service workers must be allowed to control the whole origin, and
        // the browser must revalidate so updates ship.
        builder = builder
            .header("Service-Worker-Allowed", "/")
            .header(axum::http::header::CACHE_CONTROL, "no-cache");
    }
    builder.body(Body::from(body)).ok()
}

/// Generate the PWA manifest with the configured title. The manifest is
/// derived from config — `notification_title` is the single source for the
/// push-notification title and the PWA chrome — so it is templated here
/// rather than served from the embedded copy or an override dir. Field set
/// mirrors `static/manifest.webmanifest`.
pub(crate) fn manifest_response(title: &str) -> Response {
    let body = ::serde_json::json!({
        "name": title,
        "short_name": title,
        "start_url": ".",
        "scope": ".",
        "display": "standalone",
        "background_color": "#111418",
        "theme_color": "#111418",
        "icons": [
            {
                "src": "icon.png",
                "sizes": "256x256",
                "type": "image/png",
                "purpose": "any"
            }
        ],
    });
    Response::builder()
        .header(
            axum::http::header::CONTENT_TYPE,
            "application/manifest+json",
        )
        .body(Body::from(body.to_string()))
        .expect("manifest response builds")
}
// ── The channel ──────────────────────────────────────────────────

/// Path of `webapp.<alias>`'s SQLite store, honouring its `store` pin so a
/// renamed channel keeps its devices and history.
pub fn store_path(config: &Config, alias: &str) -> Result<PathBuf> {
    let name = zeroclaw_config::alias_refs::webapp_store_name(config, alias)
        .map_err(anyhow::Error::msg)?;
    Ok(store::Store::db_path(&config.data_dir, &name))
}

/// One `[channels.webapp.<alias>]` instance: its own listener, its own
/// SQLite store (see [`store_path`]).
pub struct WebAppChannel {
    alias: String,
    listen_addr: String,
    /// Public origin for pairing links and the VAPID `sub` claim.
    public_url: String,
    store_path: PathBuf,
    /// Resolves inbound external peers from canonical state at use time; no
    /// cache (AGENTS.md single-source-of-truth rule).
    peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    /// Wakes in-process SSE streams on writes from this process.
    notify: Arc<Notify>,
    /// Devices with an open `/api/stream` in this process; Web Push skips
    /// them (design §6.6 step 5). Shared with the router's AppState.
    connected: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    notification_title: String,
    notification_preview: bool,
    cancel: OnceLock<CancellationToken>,
}

impl WebAppChannel {
    pub fn new(
        alias: impl Into<String>,
        config: &WebAppConfig,
        store_path: PathBuf,
        peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) -> Self {
        Self {
            alias: alias.into(),
            listen_addr: config.listen_addr.clone(),
            public_url: config.public_url.clone(),
            store_path,
            peer_resolver,
            notify: Arc::new(Notify::new()),
            connected: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            notification_title: config.notification_title.clone(),
            notification_preview: config.notification_preview,
            cancel: OnceLock::new(),
        }
    }

    /// Open this alias's store. Called per operation so `send()` works on a
    /// one-shot instance that never ran `listen()`; WAL plus `busy_timeout`
    /// makes concurrent handles safe.
    fn open_store(&self) -> Result<store::Store> {
        store::Store::open(&self.store_path)
    }

    /// Startup configuration validation. Returns the first problem found;
    /// callers log and propagate.
    pub(crate) fn validate(&self) -> Result<()> {
        // The channel serves plain HTTP; an unparseable bind address is a
        // misconfiguration worth failing on before the listener starts.
        self.listen_addr
            .parse::<SocketAddr>()
            .with_context(|| format!("webapp.{}: invalid listen_addr", self.alias))?;
        // The VAPID audience and pairing links need an origin users can reach;
        // refuse to start without it, and require https beyond loopback.
        let url = url::Url::parse(&self.public_url)
            .with_context(|| format!("webapp.{}: invalid public_url", self.alias))?;
        let loopback = self
            .listen_addr
            .parse::<SocketAddr>()
            .is_ok_and(|addr| addr.ip().is_loopback());
        if !loopback && url.scheme() != "https" {
            bail!(
                "webapp.{alias}: public_url must use https unless listen_addr is loopback",
                alias = self.alias
            );
        }
        Ok(())
    }

    /// The cancellation token handed out by the supervisor before `listen()`.
    fn cancel_token(&self) -> CancellationToken {
        self.cancel.get_or_init(CancellationToken::new).clone()
    }
}

#[async_trait]
impl Channel for WebAppChannel {
    fn name(&self) -> &str {
        "webapp"
    }

    async fn listen(&self, tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> Result<()> {
        // Log-and-propagate: the supervisor turns a clean Err into a restart
        // backoff, which is exactly right for a misconfigured instance.
        self.validate().map_err(|err| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": format!("{err:#}")})),
                "webapp: configuration invalid; listener not started"
            );
            err
        })?;

        let mut store = self.open_store()?;
        if let Err(err) = store.retain() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": format!("{err:#}")})),
                "webapp: startup retention sweep failed; continuing"
            );
        }

        let listener = tokio::net::TcpListener::bind(&self.listen_addr)
            .await
            .with_context(|| format!("failed to bind webapp listen_addr {}", self.listen_addr))?;
        let bound = listener
            .local_addr()
            .map_or_else(|_| self.listen_addr.clone(), |addr| addr.to_string());
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Start),
            &format!("webapp.{alias}: listening on {bound}", alias = self.alias)
        );
        // Plain HTTP by design: make the exposure explicit whenever the bind
        // address is reachable beyond loopback.
        if self
            .listen_addr
            .parse::<SocketAddr>()
            .is_ok_and(|addr| !addr.ip().is_loopback())
        {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"listen_addr": self.listen_addr.clone()})),
                "webapp: serving plain HTTP beyond loopback; expose only on trusted networks or behind a TLS-terminating proxy"
            );
        }

        let cancel = self.cancel_token();
        spawn_retention_sweep(self.store_path.clone(), cancel.clone());
        let state = http::AppState {
            alias: self.alias.clone(),
            title: self.notification_title.clone(),
            store: Arc::new(tokio::sync::Mutex::new(store)),
            tx: Some(tx),
            peer_resolver: self.peer_resolver.clone(),
            notify: self.notify.clone(),
            pair_limiter: Arc::new(pairing::PairRateLimiter::new()),
            cancel: cancel.clone(),
        };
        let router = http::build_router(state);
        serve::serve(listener, router, cancel).await
    }

    /// Store the outbound message and wake open streams. Works without
    /// `listen()` having run: the store opens on demand.
    async fn send(&self, message: &SendMessage) -> Result<()> {
        if !pairing::valid_handle(&message.recipient) {
            bail!(
                "webapp.{alias}: recipient '{recipient}' is not a valid user handle",
                alias = self.alias,
                recipient = message.recipient
            );
        }
        let mut store = self.open_store()?;
        let id = store.insert_outbound_message(&message.recipient, &message.content)?;
        self.notify.notify_waiters();
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Outbound)
                .with_attrs(::serde_json::json!({"message_id": id})),
            &format!(
                "webapp.{alias}: outbound message {id} stored for '{recipient}'",
                alias = self.alias,
                recipient = message.recipient
            )
        );
        // Best effort: the message is stored already, so a push failure
        // never fails send() (design §6.6 step 6).
        self.push_to_subscribers(&message.recipient, &message.content)
            .await;
        Ok(())
    }

    /// Set/clear the status emoji on an inbound message (design §6.7).
    /// Unknown message ids are not an error: the orchestrator races reactions
    /// against message creation.
    async fn add_reaction(&self, _channel_id: &str, message_id: &str, emoji: &str) -> Result<()> {
        self.apply_reaction(message_id, Some(emoji))
    }

    async fn remove_reaction(
        &self,
        _channel_id: &str,
        message_id: &str,
        _emoji: &str,
    ) -> Result<()> {
        self.apply_reaction(message_id, None)
    }

    async fn health_check(&self) -> bool {
        match self.open_store() {
            Ok(store) => store.ping(),
            Err(_) => false,
        }
    }

    fn is_direct_message(&self, _msg: &ChannelMessage) -> bool {
        true
    }

    fn self_handle(&self) -> Option<String> {
        // The colon guarantees this can never equal a user handle.
        Some(format!("webapp:{}", self.alias))
    }

    fn set_cancel_token(&self, token: CancellationToken) {
        let _ = self.cancel.set(token);
    }

    fn uses_cancel_token(&self) -> bool {
        true
    }
}

impl WebAppChannel {
    /// Best-effort Web Push (design §6.6 step 5, §6.8): every subscription of
    /// the recipient except devices with an open stream in this process.
    /// Failures are logged (endpoint host only — the URL is a capability)
    /// and never propagate.
    async fn push_to_subscribers(&self, user: &str, content: &str) {
        let (subs, vapid, seq) = {
            let mut store = match self.open_store() {
                Ok(store) => store,
                Err(err) => {
                    Self::log_push_failure("subscription lookup", &err.to_string());
                    return;
                }
            };
            let subs = match store.push_subscriptions_for_user(user) {
                Ok(subs) => subs,
                Err(err) => {
                    Self::log_push_failure("subscription lookup", &err.to_string());
                    return;
                }
            };
            if subs.is_empty() {
                return;
            }
            let vapid = match push::vapid(&mut store) {
                Ok(vapid) => vapid,
                Err(err) => {
                    Self::log_push_failure("VAPID key", &err.to_string());
                    return;
                }
            };
            let seq = match store.latest_seq(user) {
                Ok(seq) => seq,
                Err(err) => {
                    Self::log_push_failure("event sequence", &err.to_string());
                    return;
                }
            };
            (subs, vapid, seq)
        };
        let connected = self
            .connected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let client = zeroclaw_config::schema::build_runtime_proxy_client("channel.webapp");
        let body = if self.notification_preview {
            preview_text(content)
        } else {
            "New message".to_string()
        };
        let payload = ::serde_json::json!({
            "title": self.notification_title,
            "body": body,
            "seq": seq,
            "tag": format!("webapp-{}", self.alias),
        });
        for sub in &subs {
            if connected.contains(&sub.device_id) {
                continue;
            }
            // The endpoint URL is a capability: log its host only.
            let host = url::Url::parse(&sub.endpoint)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_else(|| "?".to_string());
            let point: [u8; 65] = match sub.p256dh.as_slice().try_into() {
                Ok(point) => point,
                Err(_) => {
                    Self::log_push_failure(
                        "subscription key",
                        &format!("device {} p256dh is not 65 bytes", sub.device_id),
                    );
                    continue;
                }
            };
            let auth_secret: [u8; 16] = match sub.auth.as_slice().try_into() {
                Ok(auth_secret) => auth_secret,
                Err(_) => {
                    Self::log_push_failure(
                        "subscription key",
                        &format!("device {} auth is not 16 bytes", sub.device_id),
                    );
                    continue;
                }
            };
            let encrypted =
                match push::encrypt(&point, &auth_secret, payload.to_string().as_bytes()) {
                    Ok(encrypted) => encrypted,
                    Err(err) => {
                        Self::log_push_failure("encryption", &err.to_string());
                        continue;
                    }
                };
            let authorization = match push::jwt(&vapid.keypair, &sub.endpoint, &self.public_url) {
                Ok(token) => format!("vapid t={token}, k={}", vapid.public_key_b64),
                Err(err) => {
                    Self::log_push_failure("VAPID JWT", &err.to_string());
                    continue;
                }
            };
            match push::deliver(&client, &sub.endpoint, &encrypted, authorization).await {
                Ok(push::Delivery::Delivered) => {}
                Ok(push::Delivery::Gone) => {
                    if let Ok(store) = self.open_store() {
                        let _ = store.delete_push_subscription(&sub.device_id);
                    }
                    ::zeroclaw_log::record!(
                        INFO,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Skip)
                            .with_attrs(
                                ::serde_json::json!({"device_id": sub.device_id, "host": host})
                            ),
                        &format!(
                            "webapp.{alias}: removed gone push subscription of device {device}",
                            alias = self.alias,
                            device = sub.device_id
                        )
                    );
                }
                Ok(push::Delivery::Failed(reason)) => {
                    Self::log_push_failure("delivery", &format!("{reason} (host {host})"));
                }
                Err(err) => {
                    Self::log_push_failure("delivery", &format!("{err:#} (host {host})"));
                }
            }
        }
    }

    fn log_push_failure(what: &str, detail: &str) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"what": what, "detail": detail})),
            "webapp: push delivery failed"
        );
    }

    /// Shared body of `add_reaction`/`remove_reaction`: parse the id, apply,
    /// record the event, wake streams.
    fn apply_reaction(&self, message_id: &str, reaction: Option<&str>) -> Result<()> {
        let Ok(parsed) = message_id.parse::<i64>() else {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Skip)
                    .with_attrs(::serde_json::json!({"message_id": message_id})),
                "webapp: reaction addressed to a non-numeric message id; ignoring"
            );
            return Ok(());
        };
        if let Some(reaction) = reaction
            && reaction.len() > MAX_REACTION_BYTES
        {
            bail!(
                "webapp.{alias}: reaction exceeds {MAX_REACTION_BYTES} bytes",
                alias = self.alias
            );
        }
        let mut store = self.open_store()?;
        let existed = store.set_reaction(parsed, reaction)?;
        if !existed {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Skip)
                    .with_attrs(::serde_json::json!({"message_id": parsed})),
                "webapp: reaction target is not an inbound message; ignoring"
            );
            return Ok(());
        }
        self.notify.notify_waiters();
        Ok(())
    }
}

impl ::zeroclaw_api::attribution::Attributable for WebAppChannel {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Channel(::zeroclaw_api::attribution::ChannelKind::WebApp)
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

/// Retention sweep for a running listener: deletes expired messages every
/// [`RETENTION_INTERVAL_SECS`] until cancelled. Uses its own store handle —
/// rows written by other processes are picked up because the sweep reads
/// committed state. The window is re-read from the store each interval, so
/// a change through the API applies without a restart.
fn spawn_retention_sweep(store_path: PathBuf, cancel: CancellationToken) {
    zeroclaw_spawn::spawn!(async move {
        let mut store = match store::Store::open(&store_path) {
            Ok(store) => store,
            Err(err) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": format!("{err:#}")})),
                    "webapp: retention sweep could not open the store; disabled"
                );
                return;
            }
        };
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(std::time::Duration::from_secs(RETENTION_INTERVAL_SECS)) => {}
            }
            if let Err(err) = store.retain() {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": format!("{err:#}")})),
                    "webapp: retention sweep failed; will retry next interval"
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(listen_addr: &str) -> WebAppConfig {
        WebAppConfig {
            enabled: true,
            listen_addr: listen_addr.to_string(),
            ..Default::default()
        }
    }

    fn channel(listen_addr: &str) -> WebAppChannel {
        WebAppChannel::new(
            "test",
            &config(listen_addr),
            PathBuf::from("/tmp/does-not-matter"),
            Arc::new(Vec::new),
        )
    }

    #[test]
    fn static_names_are_fixed() {
        // Nothing outside the fixed list is ever looked up: crafted paths
        // and unknown names both miss.
        assert!(static_asset("../secret").is_none());
        assert!(static_asset("nope").is_none());
    }

    #[test]
    fn embedded_assets_carry_their_content_types() {
        let res = static_asset("index.html").expect("embedded");
        assert_eq!(
            res.headers()[axum::http::header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        let js = static_asset("app.js").expect("embedded");
        assert_eq!(
            js.headers()[axum::http::header::CONTENT_TYPE],
            "text/javascript"
        );
    }

    #[test]
    fn self_handle_cannot_collide_with_a_user_handle() {
        let ch = channel("127.0.0.1:8095");
        // User handles match ^[a-z0-9][a-z0-9_-]{0,31}$ — no colons.
        assert_eq!(ch.self_handle().as_deref(), Some("webapp:test"));
        assert!(ch.is_direct_message(&ChannelMessage::default()));
        assert_eq!(ch.name(), "webapp");
    }

    #[tokio::test]
    async fn reactions_apply_to_inbound_messages_only() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let ch = WebAppChannel::new(
            "test",
            &config("127.0.0.1:8095"),
            store::Store::db_path(dir.path(), "test"),
            Arc::new(Vec::new),
        );
        // The channel opens its store on demand at its store path; seed a
        // message through a second handle on the same database.
        let db_path = store::Store::db_path(dir.path(), "test");
        let (in_id, _) = {
            let mut s = store::Store::open(&db_path).expect("store opens");
            s.insert_inbound_message("alex", "hello", "cid-1")
                .expect("inbound")
        };

        // Unknown and non-numeric ids are not errors: the orchestrator races
        // reactions against message creation.
        ch.add_reaction("webapp.test", "999999", "👍")
            .await
            .expect("unknown id ok");
        ch.add_reaction("webapp.test", "not-a-number", "👍")
            .await
            .expect("non-numeric id ok");

        ch.add_reaction("webapp.test", &in_id.to_string(), "👍")
            .await
            .expect("apply");
        {
            let s = store::Store::open(&db_path).expect("reopen");
            let events = s.sync_events("alex", 0, 10).expect("sync");
            let reaction = events
                .iter()
                .find(|e| e.kind == "reaction")
                .expect("reaction event");
            assert_eq!(reaction.message_id, in_id);
        }

        // Clearing works too.
        ch.remove_reaction("webapp.test", &in_id.to_string(), "👍")
            .await
            .expect("remove");

        // Reactions are capped at MAX_REACTION_BYTES (16) bytes.
        let err = ch
            .add_reaction("webapp.test", &in_id.to_string(), "😀😀😀😀😀")
            .await
            .expect_err("oversized emoji refused");
        assert!(format!("{err:#}").contains("exceeds"), "{err}");
    }
}
