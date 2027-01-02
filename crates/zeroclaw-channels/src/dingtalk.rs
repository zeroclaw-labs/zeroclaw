use anyhow::Context;
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{RwLock, watch};
use tokio::time::{self, Instant as TokioInstant};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;
use zeroclaw_api::channel::{Channel, ChannelMessage, ListenerHealth, SendDelivery, SendMessage};
use zeroclaw_config::schema::ProxiedWsStream;

const DINGTALK_BOT_CALLBACK_TOPIC: &str = "/v1.0/im/bot/messages/get";

/// Emotion feedback names, mirroring the Ekko/Hermes convention: mark the
/// inbound message 🤔Thinking on receipt, swap to 🥳Done after the reply,
/// or ❌Error when the turn ends in a terminal error notice.
const EMOTION_THINKING: &str = "🤔Thinking";
const EMOTION_DONE: &str = "🥳Done";
const EMOTION_ERROR: &str = "❌Error";

/// Completion emotion for one outbound message: an explicitly tagged
/// terminal error notice resolves to ❌Error, anything else that reaches
/// the completion swap is the successful final reply (🥳Done).
fn completion_emotion(error_notice: bool) -> &'static str {
    if error_notice {
        EMOTION_ERROR
    } else {
        EMOTION_DONE
    }
}

type TokenCache = Arc<Mutex<Option<(String, std::time::Instant)>>>;

/// DingTalk session webhooks expire ~1.5h after the inbound message that
/// issued them; proactive sends (cron announce) hours later cannot rely
/// on them and must fall back to the Open API.
const SESSION_WEBHOOK_TTL_SECS: u64 = 5400;
const DINGTALK_API_BASE: &str = "https://api.dingtalk.com";

/// One inbound session, keyed in the channel map by chat id only
/// (sender staff id for private chat, conversation id for group) — a
/// group session must never be reachable via the sender's staff id, or
/// a private announce to that person would route into the group.
/// In-memory only: Open API sends need just the routing
/// ids, and the webhook URL (which embeds a session token, never log it)
/// is a short-lived fallback.
#[derive(Clone)]
struct SessionWebhook {
    conversation_id: String,
    /// "1" private chat, "2" group chat (DingTalk conversationType).
    conversation_type: String,
    sender_staff_id: String,
    session_webhook: String,
    /// Unix seconds after which the webhook is assumed expired.
    expires_at: u64,
}

impl SessionWebhook {
    fn is_expired(&self, now: u64) -> bool {
        now >= self.expires_at
    }
}

/// Where an Open API fallback send goes when the session webhook is
/// missing, expired, or fails.
#[derive(Debug, PartialEq, Eq)]
enum FallbackTarget {
    /// Single chat: /v1.0/robot/oToMessages/batchSend with userIds.
    Oto(String),
    /// Group chat: /v1.0/robot/groupMessages/send.
    Group(String),
}

/// Classify a recipient with no remembered session. Explicit
/// `user:<staffId>` / `group:<conversationId>` prefixes win (cron
/// `delivery.to` can carry them). Otherwise a DingTalk
/// openConversationId (`cid` + base64-ish body) is a group and
/// everything else is a private staff id — staff ids are not
/// guaranteed numeric, so digits must not decide this, and the safe
/// default for an unknown id is the private chat, never a group.
fn classify_recipient(recipient: &str) -> FallbackTarget {
    if let Some(staff_id) = recipient.strip_prefix("user:") {
        return FallbackTarget::Oto(staff_id.to_string());
    }
    if let Some(conversation_id) = recipient.strip_prefix("group:") {
        return FallbackTarget::Group(conversation_id.to_string());
    }
    let is_conversation_id = recipient.strip_prefix("cid").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
    });
    if is_conversation_id {
        FallbackTarget::Group(recipient.to_string())
    } else {
        FallbackTarget::Oto(recipient.to_string())
    }
}

/// Bare routing id for session lookup: strips an explicit
/// `user:`/`group:` prefix when present.
fn bare_recipient(recipient: &str) -> &str {
    recipient
        .strip_prefix("user:")
        .or_else(|| recipient.strip_prefix("group:"))
        .unwrap_or(recipient)
}

fn fallback_target(entry: Option<&SessionWebhook>, recipient: &str) -> FallbackTarget {
    // An explicit `user:`/`group:` prefix is binding: it wins over
    // any remembered session, even a cached session whose id matches
    // the bare recipient. `user:<groupId>` (operator mistake) must
    // attempt private delivery and fail safely, never post to the
    // group; symmetrically `group:<staffId>` must never route to a
    // cached private session.
    if recipient.starts_with("user:") || recipient.starts_with("group:") {
        return classify_recipient(recipient);
    }
    // A remembered session only routes the send when the recipient
    // actually identifies that session: group sessions by their
    // conversation id, private sessions by the sender staff id. A
    // mismatched entry (e.g. a group session found via a person) must
    // never turn a private destination into a group send.
    match entry {
        Some(entry)
            if entry.conversation_type == "2"
                && bare_recipient(recipient) == entry.conversation_id =>
        {
            FallbackTarget::Group(entry.conversation_id.clone())
        }
        Some(entry)
            if entry.conversation_type != "2"
                && bare_recipient(recipient) == entry.sender_staff_id =>
        {
            FallbackTarget::Oto(entry.sender_staff_id.clone())
        }
        _ => classify_recipient(recipient),
    }
}

/// Whether a remembered session may serve as the webhook fallback
/// for `target`: session type and identity must both match the
/// (possibly explicitly prefixed) destination. A conflicting session
/// — e.g. a cached group under the id named by `user:<groupId>` —
/// is ignored, so the fallback can never post to the group webhook
/// when private delivery fails (and vice versa).
fn session_matches_target(
    entry: &SessionWebhook,
    target: &FallbackTarget,
    bare_recipient: &str,
) -> bool {
    // The entry was looked up by `bare_recipient`, so a type match
    // plus either identity match or the lookup key naming the target
    // is the same conversation. A type mismatch (cached group for a
    // `user:` destination, cached private for `group:`) never matches.
    match target {
        FallbackTarget::Oto(staff_id) => {
            entry.conversation_type != "2"
                && (&entry.sender_staff_id == staff_id || bare_recipient == staff_id)
        }
        FallbackTarget::Group(conversation_id) => {
            entry.conversation_type == "2"
                && (&entry.conversation_id == conversation_id || bare_recipient == conversation_id)
        }
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Log an access-token failure with a safe category/status only — never
/// credentials or response bodies.
fn log_token_failure(category: &str, status: Option<u16>) {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
            .with_attrs(::serde_json::json!({
                "category": category,
                "status": status,
            })),
        "dingtalk access token fetch failed"
    );
}

/// Reaction target bound to one inbound message, keyed in the channel map
/// by the `ChannelMessage.id` that the final reply carries in
/// `SendMessage.in_reply_to`. The watch channels coordinate the Thinking
/// retry task with completion: Done cancels pending retries and waits for
/// any in-flight attempt to settle before swapping reactions.
#[derive(Clone)]
struct ReactionTarget {
    msg_id: String,
    conversation_id: String,
    cancel_tx: Arc<watch::Sender<bool>>,
    settled_rx: watch::Receiver<bool>,
    created: std::time::Instant,
}

/// Thinking retry loop: attempts at 0/400/1200 ms until one succeeds or
/// completion cancels it. Always signals `settled` on exit so the Done
/// swap can wait for an in-flight attempt instead of racing it.
async fn thinking_retry_loop<F, Fut>(
    mut cancel_rx: watch::Receiver<bool>,
    settled_tx: watch::Sender<bool>,
    mut attempt: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for delay_ms in [0u64, 400, 1200] {
        if *cancel_rx.borrow() {
            break;
        }
        if delay_ms > 0 {
            tokio::select! {
                () = time::sleep(Duration::from_millis(delay_ms)) => {}
                _ = cancel_rx.changed() => break,
            }
        }
        if *cancel_rx.borrow() {
            break;
        }
        if attempt().await {
            break;
        }
    }
    let _ = settled_tx.send(true);
}

/// Fetch (and cache) a DingTalk access token. Best-effort: None on failure.
async fn dingtalk_access_token(
    api_base: &str,
    client: &reqwest::Client,
    client_id: &str,
    client_secret: &str,
    cache: &TokenCache,
) -> Option<String> {
    if let Some((token, expiry)) = cache.lock().clone()
        && expiry > std::time::Instant::now() + Duration::from_secs(60)
    {
        return Some(token);
    }
    let resp = match client
        .post(format!("{api_base}/v1.0/oauth2/accessToken"))
        .json(&serde_json::json!({"appKey": client_id, "appSecret": client_secret}))
        .timeout(Duration::from_secs(5))
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            log_token_failure("request_error", e.status().map(|s| s.as_u16()));
            return None;
        }
    };
    if !resp.status().is_success() {
        log_token_failure("http_status", Some(resp.status().as_u16()));
        return None;
    }
    let data: serde_json::Value = match resp.json().await {
        Ok(data) => data,
        Err(_) => {
            log_token_failure("parse_error", None);
            return None;
        }
    };
    let Some(token) = data.get("accessToken").and_then(|v| v.as_str()) else {
        log_token_failure("missing_token", None);
        return None;
    };
    let token = token.to_string();
    let expire_in = data
        .get("expireIn")
        .and_then(|v| v.as_u64())
        .unwrap_or(7200);
    *cache.lock() = Some((
        token.clone(),
        std::time::Instant::now() + Duration::from_secs(expire_in),
    ));
    Some(token)
}

/// One emotion reply/recall call. Best-effort: logs and returns false on
/// failure, never propagates. `msg_id` must be the raw encrypted
/// `data.msgId` from the callback, not the frame header messageId.
async fn dingtalk_emotion_call(
    client: reqwest::Client,
    client_id: String,
    client_secret: String,
    cache: TokenCache,
    action: &str,
    name: &str,
    msg_id: &str,
    conversation_id: &str,
) -> bool {
    if msg_id.is_empty() || conversation_id.is_empty() {
        return false;
    }
    let Some(token) = dingtalk_access_token(
        DINGTALK_API_BASE,
        &client,
        &client_id,
        &client_secret,
        &cache,
    )
    .await
    else {
        return false;
    };
    let body = serde_json::json!({
        "robotCode": client_id,
        "openMsgId": msg_id,
        "openConversationId": conversation_id,
        "emotionType": 2,
        "emotionName": name,
        "textEmotion": {
            "emotionId": "2659900",
            "emotionName": name,
            "text": name,
            "backgroundId": "im_bg_1",
        },
    });
    match client
        .post(format!(
            "https://api.dingtalk.com/v1.0/robot/emotion/{action}"
        ))
        .header("x-acs-dingtalk-access-token", token)
        .json(&body)
        .timeout(Duration::from_secs(5))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => true,
        Ok(resp) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "action": action,
                        "emotion": name,
                        "status": resp.status().as_u16(),
                    })),
                "dingtalk emotion call failed"
            );
            false
        }
        Err(e) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "action": action,
                        "emotion": name,
                        "error": format!("{}", e),
                    })),
                "dingtalk emotion call error"
            );
            false
        }
    }
}

#[cfg(not(test))]
const STREAM_PING_INTERVAL: Duration = Duration::from_secs(60);
#[cfg(test)]
const STREAM_PING_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(not(test))]
const STREAM_STALL_TIMEOUT: Duration = Duration::from_secs(180);
#[cfg(test)]
const STREAM_STALL_TIMEOUT: Duration = Duration::from_millis(200);

enum StreamLiveness {
    Pending,
    ReceivingUntil(TokioInstant),
    Unhealthy,
}

struct StreamLivenessGuard<'a>(&'a Mutex<StreamLiveness>);

impl Drop for StreamLivenessGuard<'_> {
    fn drop(&mut self) {
        *self.0.lock() = StreamLiveness::Unhealthy;
    }
}

async fn send_stream_frame(
    stream: &mut ProxiedWsStream,
    frame: Message,
    stall_deadline: TokioInstant,
) -> anyhow::Result<()> {
    time::timeout_at(stall_deadline, stream.send(frame))
        .await
        .context("DingTalk WebSocket write timed out")?
        .context("DingTalk WebSocket write failed")
}

/// DingTalk channel — connects via Stream Mode WebSocket for real-time messages.
/// Replies are sent through per-message session webhook URLs.
pub struct DingTalkChannel {
    client_id: String,
    client_secret: String,
    /// The alias key under `[channels.dingtalk.<alias>]` this handle is
    /// bound to. Used to scope peer-group writes and resolver lookups.
    alias: String,
    /// Resolves inbound external peers from canonical state at message-time.
    /// No cache (see AGENTS.md "Single Source Of Truth").
    peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    /// Per-chat session webhooks for sending replies (chatID -> webhook URL).
    /// DingTalk provides a unique webhook URL with each incoming message.
    session_webhooks: Arc<RwLock<HashMap<String, SessionWebhook>>>,
    /// Emotion-feedback targets keyed by inbound `ChannelMessage.id`, so
    /// Done lands on the exact message being answered even when messages
    /// overlap in the same chat.
    reaction_targets: Arc<RwLock<HashMap<String, ReactionTarget>>>,
    /// Resolves the global channels ack_reactions setting from canonical
    /// live config at reaction time. No snapshot (see AGENTS.md Single
    /// Source Of Truth): toggling the setting takes effect without a
    /// restart, and when it resolves false no Thinking/Done task starts.
    ack_reactions_resolver: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Cached DingTalk access token for emotion API calls.
    token_cache: TokenCache,
    /// Per-channel proxy URL override.
    proxy_url: Option<String>,
    /// Tracks receive deadlines and exits of this handle's supervised listener.
    stream_liveness: Mutex<StreamLiveness>,
    #[cfg(test)]
    gateway_url: Option<String>,
    #[cfg(test)]
    api_base: Option<String>,
}

/// Response from DingTalk gateway connection registration.
#[derive(serde::Deserialize)]
struct GatewayResponse {
    endpoint: String,
    ticket: String,
}

impl DingTalkChannel {
    pub fn new(
        client_id: String,
        client_secret: String,
        alias: impl Into<String>,
        peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) -> Self {
        Self {
            client_id,
            client_secret,
            alias: alias.into(),
            peer_resolver,
            session_webhooks: Arc::new(RwLock::new(HashMap::new())),
            reaction_targets: Arc::new(RwLock::new(HashMap::new())),
            ack_reactions_resolver: Arc::new(|| true),
            token_cache: Arc::new(Mutex::new(None)),
            proxy_url: None,
            stream_liveness: Mutex::new(StreamLiveness::Pending),
            #[cfg(test)]
            gateway_url: None,
            #[cfg(test)]
            api_base: None,
        }
    }

    /// Return the alias under `[channels.dingtalk.<alias>]` that this
    /// channel handle is bound to.
    pub fn alias(&self) -> &str {
        &self.alias
    }

    /// Set a per-channel proxy URL that overrides the global proxy config.
    pub fn with_proxy_url(mut self, proxy_url: Option<String>) -> Self {
        self.proxy_url = proxy_url;
        self
    }

    /// Resolve receipt/completion emotion reactions from live config
    /// (global channels ack_reactions) instead of a copied boolean.
    pub fn with_ack_reactions_resolver(
        mut self,
        ack_reactions_resolver: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        self.ack_reactions_resolver = ack_reactions_resolver;
        self
    }

    fn api_base(&self) -> &str {
        #[cfg(test)]
        if let Some(base) = &self.api_base {
            return base;
        }
        DINGTALK_API_BASE
    }

    /// Open API fallback send (robotCode = client_id): single chat via
    /// oToMessages/batchSend, group via groupMessages/send. Auth uses the
    /// robot's own appKey/appSecret token (cached), so it works long
    /// after the session webhook expires. Errors carry status/category
    /// only — never tokens or webhook URLs.
    async fn send_via_open_api(
        &self,
        target: &FallbackTarget,
        title: &str,
        content: &str,
    ) -> anyhow::Result<()> {
        let client = self.http_client();
        let token = dingtalk_access_token(
            self.api_base(),
            &client,
            &self.client_id,
            &self.client_secret,
            &self.token_cache,
        )
        .await
        .ok_or_else(|| anyhow::Error::msg("dingtalk open api: access token unavailable"))?;
        let msg_param = serde_json::json!({"title": title, "text": content}).to_string();
        let (path, body) = match target {
            FallbackTarget::Oto(staff_id) => (
                "/v1.0/robot/oToMessages/batchSend",
                serde_json::json!({
                    "robotCode": self.client_id,
                    "userIds": [staff_id],
                    "msgKey": "sampleMarkdown",
                    "msgParam": msg_param,
                }),
            ),
            FallbackTarget::Group(conversation_id) => (
                "/v1.0/robot/groupMessages/send",
                serde_json::json!({
                    "robotCode": self.client_id,
                    "openConversationId": conversation_id,
                    "msgKey": "sampleMarkdown",
                    "msgParam": msg_param,
                }),
            ),
        };
        let resp = client
            .post(format!("{}{path}", self.api_base()))
            .header("x-acs-dingtalk-access-token", token)
            .json(&body)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let status = resp.status();
        // A truncated/timed-out body must not read as success: the
        // missing `code` would pass the check below and skip the
        // webhook fallback. Propagate the read/parse error (URL
        // stripped) so the caller falls back.
        let data: serde_json::Value = resp.json().await.map_err(|e| {
            anyhow::Error::msg(format!(
                "dingtalk open api send failed: status={} unreadable response body: {}",
                status.as_u16(),
                e.without_url()
            ))
        })?;
        // v1.0 errors surface as HTTP status and/or a non-zero `code`.
        let code = data.get("code").and_then(|c| c.as_str()).unwrap_or("");
        if !status.is_success() || (!code.is_empty() && code != "0") {
            anyhow::bail!(
                "dingtalk open api send failed: status={} code={}",
                status.as_u16(),
                if code.is_empty() { "-" } else { code }
            );
        }
        Ok(())
    }

    fn ack_reactions_enabled(&self) -> bool {
        (self.ack_reactions_resolver)()
    }

    fn http_client(&self) -> reqwest::Client {
        zeroclaw_config::schema::build_channel_proxy_client(
            "channel.dingtalk",
            self.proxy_url.as_deref(),
        )
    }

    fn is_user_allowed(&self, user_id: &str) -> bool {
        let peers = (self.peer_resolver)();
        crate::allowlist::is_user_allowed(&peers, user_id, crate::allowlist::Match::Sensitive)
    }

    /// Register the reaction target for one inbound message and spawn
    /// best-effort 🤔Thinking. No-op when ack reactions are disabled.
    async fn register_reaction_target(
        &self,
        inbound_id: &str,
        msg_id: String,
        conversation_id: String,
    ) {
        if !self.ack_reactions_enabled() {
            return;
        }
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (settled_tx, settled_rx) = watch::channel(false);
        {
            let mut targets = self.reaction_targets.write().await;
            // Prune targets whose turn never produced a final reply
            // (error paths) so the map cannot grow without bound.
            targets.retain(|_, t| t.created.elapsed() < Duration::from_secs(3600));
            targets.insert(
                inbound_id.to_string(),
                ReactionTarget {
                    msg_id: msg_id.clone(),
                    conversation_id: conversation_id.clone(),
                    cancel_tx: Arc::new(cancel_tx),
                    settled_rx,
                    created: std::time::Instant::now(),
                },
            );
        }
        let client = self.http_client();
        let client_id = self.client_id.clone();
        let client_secret = self.client_secret.clone();
        let cache = self.token_cache.clone();
        ::zeroclaw_spawn::spawn!(async move {
            thinking_retry_loop(cancel_rx, settled_tx, move || {
                let client = client.clone();
                let client_id = client_id.clone();
                let client_secret = client_secret.clone();
                let cache = cache.clone();
                let msg_id = msg_id.clone();
                let conversation_id = conversation_id.clone();
                async move {
                    dingtalk_emotion_call(
                        client,
                        client_id,
                        client_secret,
                        cache,
                        "reply",
                        EMOTION_THINKING,
                        &msg_id,
                        &conversation_id,
                    )
                    .await
                }
            })
            .await;
        });
    }

    /// Take the reaction targets bound to a final reply: the primary
    /// in_reply_to plus every debounce-merged inbound ID carried in
    /// merged_in_reply_to, so merged messages do not stay Thinking.
    /// Empty when ack reactions resolve disabled; unbound or already
    /// consumed IDs are skipped.
    async fn take_reaction_targets(
        &self,
        in_reply_to: Option<&str>,
        merged_in_reply_to: &[String],
    ) -> Vec<ReactionTarget> {
        if !self.ack_reactions_enabled() {
            return Vec::new();
        }
        let mut targets = self.reaction_targets.write().await;
        let mut taken = Vec::new();
        for inbound_id in in_reply_to
            .into_iter()
            .chain(merged_in_reply_to.iter().map(String::as_str))
        {
            if let Some(target) = targets.remove(inbound_id) {
                taken.push(target);
            }
        }
        taken
    }

    /// Spawn the completion swap for every bound target: cancel pending
    /// Thinking retries, wait for any in-flight attempt to settle, recall
    /// Thinking, then reply the completion emotion (🥳Done for the final
    /// reply, ❌Error for a terminal error notice). Off the reply path.
    async fn spawn_completion_reaction(&self, message: &SendMessage, emotion: &'static str) {
        let targets = self
            .take_reaction_targets(message.in_reply_to.as_deref(), &message.merged_in_reply_to)
            .await;
        if targets.is_empty() {
            return;
        }
        let client = self.http_client();
        let client_id = self.client_id.clone();
        let client_secret = self.client_secret.clone();
        let cache = self.token_cache.clone();
        ::zeroclaw_spawn::spawn!(async move {
            for target in targets {
                let _ = target.cancel_tx.send(true);
                let mut settled_rx = target.settled_rx.clone();
                let _ = settled_rx.wait_for(|settled| *settled).await;
                dingtalk_emotion_call(
                    client.clone(),
                    client_id.clone(),
                    client_secret.clone(),
                    cache.clone(),
                    "recall",
                    EMOTION_THINKING,
                    &target.msg_id,
                    &target.conversation_id,
                )
                .await;
                dingtalk_emotion_call(
                    client.clone(),
                    client_id.clone(),
                    client_secret.clone(),
                    cache.clone(),
                    "reply",
                    emotion,
                    &target.msg_id,
                    &target.conversation_id,
                )
                .await;
            }
        });
    }

    fn parse_stream_data(frame: &serde_json::Value) -> Option<serde_json::Value> {
        match frame.get("data") {
            Some(serde_json::Value::String(raw)) => serde_json::from_str(raw).ok(),
            Some(serde_json::Value::Object(_)) => frame.get("data").cloned(),
            _ => None,
        }
    }

    /// Text of a robot callback. Plain messages carry it in `text.content`;
    /// text sent together with an inline picture arrives as msgtype
    /// `richText`, whose `content.richText` list holds the text segments
    /// alongside the picture items. A voice message arrives as msgtype
    /// `audio` with DingTalk's speech-to-text result in `content.recognition`.
    fn extract_text(data: &serde_json::Value) -> String {
        let msgtype = data.get("msgtype").and_then(|t| t.as_str());
        if msgtype == Some("audio") {
            return data
                .get("content")
                .and_then(|c| c.get("recognition"))
                .and_then(|r| r.as_str())
                .unwrap_or("")
                .to_string();
        }
        if msgtype == Some("richText") {
            return data
                .get("content")
                .and_then(|c| c.get("richText"))
                .and_then(|r| r.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
        }
        data.get("text")
            .and_then(|t| t.get("content"))
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_string()
    }

    fn resolve_chat_id(data: &serde_json::Value, sender_id: &str) -> String {
        let is_private_chat = data
            .get("conversationType")
            .and_then(|value| {
                value
                    .as_str()
                    .map(|v| v == "1")
                    .or_else(|| value.as_i64().map(|v| v == 1))
            })
            .unwrap_or(true);

        if is_private_chat {
            sender_id.to_string()
        } else {
            data.get("conversationId")
                .and_then(|c| c.as_str())
                .unwrap_or(sender_id)
                .to_string()
        }
    }

    /// Register a connection with DingTalk's gateway to get a WebSocket endpoint.
    async fn register_connection(&self) -> anyhow::Result<GatewayResponse> {
        let gateway_url = "https://api.dingtalk.com/v1.0/gateway/connections/open";
        #[cfg(test)]
        let gateway_url = self.gateway_url.as_deref().unwrap_or(gateway_url);
        let body = serde_json::json!({
            "clientId": self.client_id,
            "clientSecret": self.client_secret,
            "subscriptions": [
                {
                    "type": "CALLBACK",
                    "topic": DINGTALK_BOT_CALLBACK_TOPIC,
                }
            ],
        });

        let resp = self
            .http_client()
            .post(gateway_url)
            .json(&body)
            .send()
            .await?;

        let resp = crate::util::ensure_success(resp, "gateway registration").await?;

        let gw: GatewayResponse = resp.json().await?;
        Ok(gw)
    }
}

impl ::zeroclaw_api::attribution::Attributable for DingTalkChannel {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Channel(
            ::zeroclaw_api::attribution::ChannelKind::DingTalk,
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[async_trait]
impl Channel for DingTalkChannel {
    fn name(&self) -> &str {
        "dingtalk"
    }

    async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
        self.send_with_delivery(message).await.map(|_| ())
    }

    async fn send_with_delivery(&self, message: &SendMessage) -> anyhow::Result<SendDelivery> {
        let result = async {
            let title = message.subject.as_deref().unwrap_or("ZeroClaw");
            let entry = {
                let webhooks = self.session_webhooks.read().await;
                webhooks.get(bare_recipient(&message.recipient)).cloned()
            };
            // 1) Open API primary. The recipient already carries what it
            // needs: private-chat recipient is the sender staff id
            // (oTo batchSend userIds), group recipient is the
            // conversation id (groupMessages/send openConversationId);
            // a remembered session disambiguates when present. Unlike
            // the session webhook (~1.5h expiry) this works for cron
            // announce hours after the last inbound, and after restarts
            // with no persisted state.
            let target = fallback_target(entry.as_ref(), &message.recipient);
            let open_api_error = match self
                .send_via_open_api(&target, title, &message.content)
                .await
            {
                Ok(()) => return Ok(SendDelivery::Text),
                Err(e) => e,
            };
            // 2) Session webhook fallback, while it is still fresh
            // (covers Open API permission/scope gaps for in-conversation
            // replies).
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "recipient": message.recipient,
                        "reason": format!("{open_api_error:#}"),
                    })),
                "dingtalk: open api send failed, falling back to session webhook"
            );
            let webhook_error = match &entry {
                Some(entry)
                    if session_matches_target(
                        entry,
                        &target,
                        bare_recipient(&message.recipient),
                    ) && !entry.is_expired(now_unix()) =>
                {
                    let body = serde_json::json!({
                        "msgtype": "markdown",
                        "markdown": {"title": title, "text": message.content}
                    });
                    // The session webhook URL carries the session's access
                    // token in its query, and a reqwest transport error
                    // repeats the URL. A failed send is logged and handed
                    // to the model, so the URL is stripped first.
                    let attempt = async {
                        let resp = self
                            .http_client()
                            .post(&entry.session_webhook)
                            .json(&body)
                            .timeout(Duration::from_secs(10))
                            .send()
                            .await
                            .map_err(reqwest::Error::without_url)?;
                        let resp = crate::util::ensure_success(resp, "webhook reply").await?;
                        // DingTalk rejects a reply (expired session
                        // webhook, rate limit, oversized content) with
                        // HTTP 200 and a non-zero `errcode`; success is
                        // {"errcode":0,"errmsg":"ok"}. A body that cannot
                        // be read means the reply's outcome is unknown, so
                        // it is a failed send; a readable body that is not
                        // JSON or has no `errcode` is still accepted, but
                        // cannot confirm delivery.
                        let text = resp.text().await.map_err(reqwest::Error::without_url)?;
                        let result: serde_json::Value =
                            serde_json::from_str(&text).unwrap_or_default();
                        let Some(errcode) = result.get("errcode").and_then(|v| v.as_i64()) else {
                            return Ok(SendDelivery::Unconfirmed);
                        };
                        if errcode != 0 {
                            let errmsg = result
                                .get("errmsg")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown error");
                            anyhow::bail!(
                                "DingTalk webhook reply error (errcode={errcode}): {errmsg}"
                            );
                        }
                        Ok(SendDelivery::Text)
                    }
                    .await;
                    match attempt {
                        Ok(delivery) => return Ok(delivery),
                        Err(e) => e,
                    }
                }
                Some(entry)
                    if session_matches_target(
                        entry,
                        &target,
                        bare_recipient(&message.recipient),
                    ) =>
                {
                    anyhow::Error::msg("session webhook expired")
                }
                _ => anyhow::Error::msg("no session webhook for recipient"),
            };
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "recipient": message.recipient,
                        "reason": format!("{webhook_error:#}"),
                    })),
                "dingtalk: delivery failed (open api and session webhook)"
            );
            Err(anyhow::Error::msg(format!(
                "dingtalk delivery failed: open api: {open_api_error:#}; webhook: {webhook_error:#}"
            )))
        }
        .await;
        if message.error_notice {
            // Terminal error notice: resolve 🤔Thinking to ❌Error on
            // the exact inbound (plus merged) messages even if the notice
            // itself failed to deliver, so Thinking is never stranded.
            // Plain sends without the tag (runtime commands, notices)
            // never touch reactions.
            self.spawn_completion_reaction(message, completion_emotion(true))
                .await;
        }
        result
    }

    /// Final reply delivery: only a successful final reply swaps
    /// 🤔Thinking for 🥳Done, on the exact inbound message named by
    /// `in_reply_to`. Plain `send` never marks Done; a plain send tagged
    /// `error_notice` swaps to ❌Error instead.
    async fn send_final(&self, message: &SendMessage) -> anyhow::Result<()> {
        self.send(message).await?;
        self.spawn_completion_reaction(message, EMOTION_DONE).await;
        Ok(())
    }

    async fn complete_final_reply(&self, message: &SendMessage) -> anyhow::Result<()> {
        self.spawn_completion_reaction(message, EMOTION_DONE).await;
        Ok(())
    }

    async fn listen(&self, tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        let _liveness_guard = StreamLivenessGuard(&self.stream_liveness);
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "registering gateway connection..."
        );

        let connect_deadline = TokioInstant::now() + STREAM_STALL_TIMEOUT;
        let gw = time::timeout_at(connect_deadline, self.register_connection())
            .await
            .context("DingTalk gateway registration timed out")??;
        let ws_url = format!("{}?ticket={}", gw.endpoint, gw.ticket);

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "connecting to stream WebSocket..."
        );
        let connect = zeroclaw_config::schema::ws_connect_with_proxy(
            &ws_url,
            "channel.dingtalk",
            self.proxy_url.as_deref(),
        );
        let (mut ws_stream, _) = time::timeout_at(connect_deadline, connect)
            .await
            .context("DingTalk WebSocket connection timed out")??;
        let connected_at = TokioInstant::now();
        let mut next_ping = connected_at + STREAM_PING_INTERVAL;

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "connected and listening for messages..."
        );

        loop {
            let stall_deadline = match *self.stream_liveness.lock() {
                StreamLiveness::ReceivingUntil(deadline) => deadline,
                _ => connected_at + STREAM_STALL_TIMEOUT,
            };
            let msg = tokio::select! {
                biased;
                () = time::sleep_until(stall_deadline) => {
                    anyhow::bail!("DingTalk WebSocket stalled waiting for inbound frames");
                }
                msg = ws_stream.next() => msg,
                () = time::sleep_until(next_ping) => {
                    send_stream_frame(&mut ws_stream, Message::Ping(Default::default()), stall_deadline).await?;
                    next_ping = TokioInstant::now() + STREAM_PING_INTERVAL;
                    continue;
                }
            };

            let Some(msg) = msg else { break };
            let msg = match msg {
                Ok(Message::Close(_)) => break,
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                        "WebSocket error"
                    );
                    return Err(e.into());
                }
                Ok(Message::Frame(_)) => continue,
                Ok(msg) => msg,
            };

            let received_at = TokioInstant::now();
            let stall_deadline = received_at + STREAM_STALL_TIMEOUT;
            next_ping = received_at + STREAM_PING_INTERVAL;
            *self.stream_liveness.lock() = StreamLiveness::ReceivingUntil(stall_deadline);

            let text = match msg {
                Message::Text(text) => text,
                Message::Ping(payload) => {
                    send_stream_frame(&mut ws_stream, Message::Pong(payload), stall_deadline)
                        .await?;
                    continue;
                }
                _ => continue,
            };

            let frame: serde_json::Value = match serde_json::from_str(text.as_ref()) {
                Ok(v) => v,
                Err(_) => continue,
            };

            let frame_type = frame.get("type").and_then(|t| t.as_str()).unwrap_or("");

            match frame_type {
                "SYSTEM" => {
                    // Respond to system pings to keep the connection alive
                    let message_id = frame
                        .get("headers")
                        .and_then(|h| h.get("messageId"))
                        .and_then(|m| m.as_str())
                        .unwrap_or("");

                    let pong = serde_json::json!({
                        "code": 200,
                        "headers": {
                            "contentType": "application/json",
                            "messageId": message_id,
                        },
                        "message": "OK",
                        "data": "",
                    });

                    let pong = Message::Text(pong.to_string().into());
                    if let Err(e) = send_stream_frame(&mut ws_stream, pong, stall_deadline).await {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                            "failed to send pong"
                        );
                        return Err(e);
                    }
                }
                "EVENT" | "CALLBACK" => {
                    // Parse the chatbot callback data from the frame.
                    let data = match Self::parse_stream_data(&frame) {
                        Some(v) => v,
                        None => {
                            ::zeroclaw_log::record!(
                                DEBUG,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                ),
                                "frame has no parseable data payload"
                            );
                            continue;
                        }
                    };

                    // Extract message content
                    let content = Self::extract_text(&data);
                    let content = content.trim();

                    if content.is_empty() {
                        continue;
                    }

                    let sender_id = data
                        .get("senderStaffId")
                        .and_then(|s| s.as_str())
                        .unwrap_or("unknown");

                    if !self.is_user_allowed(sender_id) {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"sender_id": sender_id})),
                            "ignoring message from unauthorized user"
                        );
                        continue;
                    }

                    // Private chat uses sender ID, group chat uses conversation ID.
                    let chat_id = Self::resolve_chat_id(&data, sender_id);

                    // Remember the session (in memory only) so sends
                    // can be routed: conversation type + sender staff
                    // id disambiguate Open API oTo vs group sends. The
                    // webhook itself expires ~1.5h after this message
                    // and is only a fallback; Open API is primary, so
                    // nothing here needs to survive a restart.
                    if let Some(webhook) = data.get("sessionWebhook").and_then(|w| w.as_str()) {
                        let expires_at = data
                            .get("sessionWebhookExpiredTime")
                            .and_then(|v| v.as_u64())
                            .map(|ms| ms / 1000)
                            .filter(|secs| *secs > now_unix())
                            .unwrap_or_else(|| now_unix() + SESSION_WEBHOOK_TTL_SECS);
                        let conversation_type = data
                            .get("conversationType")
                            .and_then(|v| {
                                v.as_str()
                                    .map(str::to_string)
                                    .or_else(|| v.as_i64().map(|n| n.to_string()))
                            })
                            .unwrap_or_else(|| "1".to_string());
                        let entry = SessionWebhook {
                            conversation_id: data
                                .get("conversationId")
                                .and_then(|c| c.as_str())
                                .unwrap_or(&chat_id)
                                .to_string(),
                            conversation_type,
                            sender_staff_id: sender_id.to_string(),
                            session_webhook: webhook.to_string(),
                            expires_at,
                        };
                        {
                            let mut webhooks =
                                time::timeout_at(stall_deadline, self.session_webhooks.write())
                                    .await
                                    .context("DingTalk session webhook update timed out")?;
                            // Key by chat id only (staff id for private,
                            // conversation id for group). Indexing a
                            // group session by sender staff id too would
                            // let a private announce to that person
                            // route into the group.
                            webhooks.insert(chat_id.clone(), entry);
                        }
                    }

                    // Emotion feedback: bind the raw msgId/conversationId
                    // to this inbound message's id (the final reply
                    // carries it in `in_reply_to`) and mark 🤔Thinking.
                    let inbound_id = Uuid::new_v4().to_string();
                    if let (Some(msg_id), Some(conversation_id)) = (
                        data.get("msgId").and_then(|m| m.as_str()),
                        data.get("conversationId").and_then(|c| c.as_str()),
                    ) {
                        self.register_reaction_target(
                            &inbound_id,
                            msg_id.to_string(),
                            conversation_id.to_string(),
                        )
                        .await;
                    }

                    // Secure dispatch capacity before acknowledging delivery to DingTalk.
                    let permit = time::timeout_at(stall_deadline, tx.reserve())
                        .await
                        .context("DingTalk message dispatch timed out")?
                        .context("DingTalk message channel closed")?;

                    // Acknowledge the event
                    let message_id = frame
                        .get("headers")
                        .and_then(|h| h.get("messageId"))
                        .and_then(|m| m.as_str())
                        .unwrap_or("");

                    let ack = serde_json::json!({
                        "code": 200,
                        "headers": {
                            "contentType": "application/json",
                            "messageId": message_id,
                        },
                        "message": "OK",
                        "data": "",
                    });
                    let ack = Message::Text(ack.to_string().into());
                    send_stream_frame(&mut ws_stream, ack, stall_deadline).await?;

                    let channel_msg = ChannelMessage {
                        id: inbound_id,
                        sender: sender_id.to_string(),
                        reply_target: chat_id,
                        content: content.to_string(),
                        channel: "dingtalk".to_string(),
                        channel_alias: Some(self.alias.clone()),
                        timestamp: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs(),
                        thread_ts: None,
                        interruption_scope_id: None,
                        attachments: vec![],
                        subject: None,

                        ..Default::default()
                    };

                    permit.send(channel_msg);
                }
                _ => {}
            }
        }

        anyhow::bail!("WebSocket stream ended")
    }

    fn listener_health(&self) -> Option<ListenerHealth> {
        Some(match *self.stream_liveness.lock() {
            StreamLiveness::Pending => ListenerHealth::Pending,
            StreamLiveness::ReceivingUntil(deadline) if TokioInstant::now() < deadline => {
                ListenerHealth::Healthy
            }
            _ => ListenerHealth::Unhealthy,
        })
    }

    async fn health_check(&self) -> bool {
        self.register_connection().await.is_ok()
    }

    async fn start_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        // No typing-indicator API in the DingTalk Open Platform.
        Ok(())
    }

    async fn stop_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_tungstenite::accept_async;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    async fn mock_stream_gateway() -> (DingTalkChannel, MockServer, TcpListener) {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}/stream", socket.local_addr().unwrap()); // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
        let gateway = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "endpoint": endpoint,
                "ticket": "test-ticket",
            })))
            .mount(&gateway)
            .await;

        let mut channel =
            DingTalkChannel::new("id".into(), "secret".into(), "test", Arc::new(Vec::new));
        channel.gateway_url = Some(gateway.uri());
        (channel, gateway, socket)
    }

    #[tokio::test]
    async fn listener_replies_to_server_ping_and_reports_health() {
        time::timeout(TEST_TIMEOUT, async {
            let (channel, _gateway, socket) = mock_stream_gateway().await;
            let (tx, _rx) = mpsc::channel(1);
            let peer = async {
                let (stream, _) = socket.accept().await.unwrap();
                let mut stream = accept_async(stream).await.unwrap();
                let payload = b"server ping";
                stream.send(Message::Ping(payload.as_slice().into())).await.unwrap();
                loop {
                    match stream.next().await {
                        Some(Ok(Message::Pong(reply))) => {
                            assert_eq!(reply.as_ref(), payload);
                            break;
                        }
                        Some(Ok(Message::Ping(_))) => continue,
                        other => panic!("expected Pong, got {other:?}"),
                    }
                }
                assert_eq!(channel.listener_health(), Some(ListenerHealth::Healthy));
            };
            tokio::select! {
                () = peer => {}
                result = channel.listen(tx) => panic!("listener exited before replying: {result:?}"),
            }
            assert_eq!(channel.listener_health(), Some(ListenerHealth::Unhealthy));
        })
        .await
        .expect("Ping/Pong exchange timed out");
    }

    #[tokio::test]
    async fn listener_pings_then_exits_when_the_peer_stays_silent() {
        time::timeout(TEST_TIMEOUT, async {
            let (channel, _gateway, socket) = mock_stream_gateway().await;
            let (tx, _rx) = mpsc::channel(1);
            let silent_peer = async {
                let (stream, _) = socket.accept().await.unwrap();
                let mut stream = accept_async(stream).await.unwrap();
                let message = stream.next().await;
                assert!(matches!(message, Some(Ok(Message::Ping(_)))), "{message:?}");
                assert_eq!(channel.listener_health(), Some(ListenerHealth::Pending));
                // Keep the socket open without polling it again to avoid flushing its automatic Pong.
                stream
            };
            let (result, _open_socket) = tokio::join!(channel.listen(tx), silent_peer);
            let error = result.unwrap_err();
            assert!(error.to_string().contains("stalled"), "{error:#}");
            assert_eq!(channel.listener_health(), Some(ListenerHealth::Unhealthy));
        })
        .await
        .expect("silent listener did not exit");
    }

    #[tokio::test(start_paused = true)]
    async fn listener_health_expires_at_the_receive_deadline() {
        time::timeout(TEST_TIMEOUT, async {
            let channel =
                DingTalkChannel::new("id".into(), "secret".into(), "test", Arc::new(Vec::new));
            assert_eq!(channel.listener_health(), Some(ListenerHealth::Pending));
            *channel.stream_liveness.lock() =
                StreamLiveness::ReceivingUntil(TokioInstant::now() + STREAM_STALL_TIMEOUT);
            time::advance(STREAM_STALL_TIMEOUT - Duration::from_millis(1)).await;
            assert_eq!(channel.listener_health(), Some(ListenerHealth::Healthy));
            time::advance(Duration::from_millis(1)).await;
            assert_eq!(channel.listener_health(), Some(ListenerHealth::Unhealthy));
        })
        .await
        .expect("listener health transitions timed out");
    }

    fn fake_reaction_target(msg_id: &str) -> ReactionTarget {
        let (cancel_tx, _cancel_rx) = watch::channel(false);
        let (_settled_tx, settled_rx) = watch::channel(true);
        ReactionTarget {
            msg_id: msg_id.to_string(),
            conversation_id: "cid".to_string(),
            cancel_tx: Arc::new(cancel_tx),
            settled_rx,
            created: std::time::Instant::now(),
        }
    }

    #[tokio::test]
    async fn reaction_target_binds_to_inbound_message_not_recipient() {
        // Overlapping messages in one chat: each final reply must take
        // its own inbound message target, never the newest one.
        let ch = DingTalkChannel::new("id".into(), "secret".into(), "test", Arc::new(Vec::new));
        {
            let mut targets = ch.reaction_targets.write().await;
            targets.insert("inbound-1".into(), fake_reaction_target("msg-1"));
            targets.insert("inbound-2".into(), fake_reaction_target("msg-2"));
        }
        let first = ch.take_reaction_targets(Some("inbound-1"), &[]).await;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].msg_id, "msg-1");
        // Already consumed / unknown / unbound sends skip the reaction.
        assert!(
            ch.take_reaction_targets(Some("inbound-1"), &[])
                .await
                .is_empty()
        );
        assert!(
            ch.take_reaction_targets(Some("unknown"), &[])
                .await
                .is_empty()
        );
        assert!(ch.take_reaction_targets(None, &[]).await.is_empty());
        let second = ch.take_reaction_targets(Some("inbound-2"), &[]).await;
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].msg_id, "msg-2");
    }

    #[tokio::test]
    async fn merged_messages_are_cleared_together_on_completion() {
        // Debounce merged inbound-2 and inbound-3 into the turn answering
        // inbound-1: the final reply must take all three targets so none
        // stays Thinking, while an unrelated overlapping message is left.
        let ch = DingTalkChannel::new("id".into(), "secret".into(), "test", Arc::new(Vec::new));
        {
            let mut targets = ch.reaction_targets.write().await;
            targets.insert("inbound-1".into(), fake_reaction_target("msg-1"));
            targets.insert("inbound-2".into(), fake_reaction_target("msg-2"));
            targets.insert("inbound-3".into(), fake_reaction_target("msg-3"));
            targets.insert("other".into(), fake_reaction_target("msg-other"));
        }
        let merged = vec!["inbound-2".to_string(), "inbound-3".to_string()];
        let taken = ch.take_reaction_targets(Some("inbound-1"), &merged).await;
        let msg_ids: Vec<&str> = taken.iter().map(|t| t.msg_id.as_str()).collect();
        assert_eq!(msg_ids, ["msg-1", "msg-2", "msg-3"]);
        let remaining = ch.reaction_targets.read().await;
        assert_eq!(remaining.len(), 1);
        assert!(remaining.contains_key("other"));
    }

    #[tokio::test]
    async fn error_notice_resolves_to_error_and_consumes_merged_targets() {
        // A failed turn ends with a plain send tagged error_notice, not
        // send_final: it must still consume the primary + merged targets
        // and resolve to ❌Error, never strand 🤔Thinking or mark Done.
        assert_eq!(completion_emotion(true), EMOTION_ERROR);
        assert_eq!(completion_emotion(false), EMOTION_DONE);
        let ch = DingTalkChannel::new("id".into(), "secret".into(), "test", Arc::new(Vec::new));
        {
            let mut targets = ch.reaction_targets.write().await;
            targets.insert("inbound-1".into(), fake_reaction_target("msg-1"));
            targets.insert("inbound-2".into(), fake_reaction_target("msg-2"));
            targets.insert("other".into(), fake_reaction_target("msg-other"));
        }
        let notice = SendMessage::new("error", "chat")
            .in_reply_to(Some("inbound-1".into()))
            .merged_in_reply_to(vec!["inbound-2".into()])
            .error_notice();
        assert!(notice.error_notice);
        let taken = ch
            .take_reaction_targets(notice.in_reply_to.as_deref(), &notice.merged_in_reply_to)
            .await;
        let msg_ids: Vec<&str> = taken.iter().map(|t| t.msg_id.as_str()).collect();
        assert_eq!(msg_ids, ["msg-1", "msg-2"]);
        assert_eq!(ch.reaction_targets.read().await.len(), 1);
    }

    #[tokio::test]
    async fn complete_final_reply_consumes_thinking_targets_without_sending() {
        let ch = DingTalkChannel::new("id".into(), "secret".into(), "test", Arc::new(Vec::new));
        {
            let mut targets = ch.reaction_targets.write().await;
            targets.insert("inbound-1".into(), fake_reaction_target("msg-1"));
            targets.insert("inbound-2".into(), fake_reaction_target("msg-2"));
        }
        let reply = SendMessage::new("already delivered", "chat")
            .in_reply_to(Some("inbound-1".into()))
            .merged_in_reply_to(vec!["inbound-2".into()]);
        ch.complete_final_reply(&reply).await.unwrap();
        assert!(
            ch.reaction_targets.read().await.is_empty(),
            "a skipped final reply must still resolve Thinking on the answered messages"
        );
    }

    #[tokio::test]
    async fn ack_reactions_resolver_reads_live_setting() {
        // The resolver reads canonical config at reaction time: flipping
        // the setting after construction changes behavior with no restart.
        use std::sync::atomic::{AtomicBool, Ordering};
        let enabled = Arc::new(AtomicBool::new(false));
        let flag = enabled.clone();
        let ch = DingTalkChannel::new("id".into(), "secret".into(), "test", Arc::new(Vec::new))
            .with_ack_reactions_resolver(Arc::new(move || flag.load(Ordering::SeqCst)));
        ch.register_reaction_target("inbound-1", "msg-1".into(), "cid".into())
            .await;
        assert!(ch.reaction_targets.read().await.is_empty());
        ch.reaction_targets
            .write()
            .await
            .insert("inbound-1".into(), fake_reaction_target("msg-1"));
        assert!(
            ch.take_reaction_targets(Some("inbound-1"), &[])
                .await
                .is_empty()
        );
        enabled.store(true, Ordering::SeqCst);
        let taken = ch.take_reaction_targets(Some("inbound-1"), &[]).await;
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].msg_id, "msg-1");
    }

    #[tokio::test(start_paused = true)]
    async fn thinking_retries_stop_on_completion_cancel() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let attempts = Arc::new(AtomicUsize::new(0));
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (settled_tx, mut settled_rx) = watch::channel(false);
        let counter = attempts.clone();
        let task =
            ::zeroclaw_spawn::spawn!(thinking_retry_loop(cancel_rx, settled_tx, move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    false
                }
            }));
        // First attempt runs immediately and fails; cancel during the
        // 400 ms retry delay (reply finished) and let time run out.
        time::advance(Duration::from_millis(100)).await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        cancel_tx.send(true).unwrap();
        time::advance(Duration::from_secs(5)).await;
        task.await.unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(*settled_rx.borrow_and_update());
    }

    #[test]
    fn test_name() {
        let ch = DingTalkChannel::new(
            "id".into(),
            "secret".into(),
            "dingtalk_test_alias",
            Arc::new(Vec::new),
        );
        assert_eq!(ch.name(), "dingtalk");
    }

    /// The session webhook URL carries an access token and a reqwest transport
    /// error repeats the URL. The server closes the connection, so the send
    /// fails the way a refused connection or a timeout does.
    #[tokio::test]
    async fn send_transport_error_does_not_carry_the_session_webhook_url() {
        const SESSION: &str = "DINGTALK-TEST-SESSION-0123456789";
        // A server that closes every connection: the request fails at the
        // transport level on every platform, and the port stays this test's.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        zeroclaw_spawn::spawn!(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        let url = format!("http://{addr}/robot/sendBySession?session={SESSION}");
        let ch = DingTalkChannel::new(
            "id".into(),
            "secret".into(),
            "dingtalk_test_alias",
            Arc::new(Vec::new),
        );
        let mut ch = ch;
        ch.api_base = Some(format!("http://{addr}"));
        ch.session_webhooks.write().await.insert(
            "chat-1".to_string(),
            SessionWebhook {
                conversation_id: "cid-1".into(),
                conversation_type: "1".into(),
                sender_staff_id: "staff-1".into(),
                session_webhook: url,
                expires_at: now_unix() + 3600,
            },
        );

        let err = ch
            .send(&SendMessage::new("hello", "chat-1"))
            .await
            .expect_err("the server closes the connection");
        let chain = format!("{err:#}");
        assert!(
            chain.contains("dingtalk delivery failed"),
            "expected a delivery error, got {chain}"
        );
        for rendered in [format!("{err}"), chain, format!("{err:?}")] {
            assert!(
                !rendered.contains(SESSION),
                "transport error carries the session webhook URL: {rendered}"
            );
        }
    }

    /// DingTalk reports a rejected reply (expired session webhook, rate
    /// limit, oversized content) as HTTP 200 with a non-zero `errcode`.
    #[tokio::test]
    async fn send_reports_a_nonzero_errcode_in_a_200_reply() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "errcode": 300001,
                "errmsg": "session expired",
            })))
            .mount(&server)
            .await;
        let ch = DingTalkChannel::new(
            "id".into(),
            "secret".into(),
            "dingtalk_test_alias",
            Arc::new(Vec::new),
        );
        let mut ch = ch;
        ch.api_base = Some("http://127.0.0.1:1".into());
        ch.session_webhooks.write().await.insert(
            "chat-1".to_string(),
            SessionWebhook {
                conversation_id: "cid-1".into(),
                conversation_type: "1".into(),
                sender_staff_id: "staff-1".into(),
                session_webhook: format!("{}/robot/sendBySession?session=s", server.uri()),
                expires_at: now_unix() + 3600,
            },
        );

        let err = ch
            .send(&SendMessage::new("hello", "chat-1"))
            .await
            .expect_err("a non-zero errcode is a failed send");
        let chain = format!("{err:#}");
        assert!(chain.contains("errcode=300001"), "{chain}");
        assert!(chain.contains("session expired"), "{chain}");
    }

    /// A reply whose body breaks off before Content-Length is reached cannot
    /// be checked for an `errcode`, so the send is reported as failed.
    #[tokio::test]
    async fn send_reports_a_truncated_reply_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const SESSION: &str = "DINGTALK-TEST-SESSION-0123456789";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        zeroclaw_spawn::spawn!(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                          content-length: 100\r\n\r\n{\"errcode\":3",
                    )
                    .await;
                let _ = stream.shutdown().await;
            }
        });
        let ch = DingTalkChannel::new(
            "id".into(),
            "secret".into(),
            "dingtalk_test_alias",
            Arc::new(Vec::new),
        );
        let mut ch = ch;
        ch.api_base = Some("http://127.0.0.1:1".into());
        ch.session_webhooks.write().await.insert(
            "chat-1".to_string(),
            SessionWebhook {
                conversation_id: "cid-1".into(),
                conversation_type: "1".into(),
                sender_staff_id: "staff-1".into(),
                session_webhook: format!("http://{addr}/robot/sendBySession?session={SESSION}"),
                expires_at: now_unix() + 3600,
            },
        );

        let err = ch
            .send(&SendMessage::new("hello", "chat-1"))
            .await
            .expect_err("a truncated reply body is a failed send");
        for rendered in [format!("{err}"), format!("{err:#}"), format!("{err:?}")] {
            assert!(
                !rendered.contains(SESSION),
                "body read error carries the session webhook URL: {rendered}"
            );
        }
    }

    #[tokio::test]
    async fn send_accepts_a_non_json_reply() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .expect(2)
            .mount(&server)
            .await;
        let ch = DingTalkChannel::new(
            "id".into(),
            "secret".into(),
            "dingtalk_test_alias",
            Arc::new(Vec::new),
        );
        let mut ch = ch;
        ch.api_base = Some("http://127.0.0.1:1".into());
        ch.session_webhooks.write().await.insert(
            "chat-1".to_string(),
            SessionWebhook {
                conversation_id: "cid-1".into(),
                conversation_type: "1".into(),
                sender_staff_id: "staff-1".into(),
                session_webhook: format!("{}/robot/sendBySession?session=s", server.uri()),
                expires_at: now_unix() + 3600,
            },
        );

        let message = SendMessage::new("hello", "chat-1");
        ch.send(&message).await.unwrap();
        assert_eq!(
            ch.send_with_delivery(&message).await.unwrap(),
            SendDelivery::Unconfirmed
        );
    }

    #[tokio::test]
    async fn send_accepts_a_zero_errcode_reply() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "errcode": 0,
                "errmsg": "ok",
            })))
            .expect(2)
            .mount(&server)
            .await;
        let ch = DingTalkChannel::new(
            "id".into(),
            "secret".into(),
            "dingtalk_test_alias",
            Arc::new(Vec::new),
        );
        let mut ch = ch;
        ch.api_base = Some("http://127.0.0.1:1".into());
        ch.session_webhooks.write().await.insert(
            "chat-1".to_string(),
            SessionWebhook {
                conversation_id: "cid-1".into(),
                conversation_type: "1".into(),
                sender_staff_id: "staff-1".into(),
                session_webhook: format!("{}/robot/sendBySession?session=s", server.uri()),
                expires_at: now_unix() + 3600,
            },
        );

        let message = SendMessage::new("hello", "chat-1");
        ch.send(&message).await.unwrap();
        assert_eq!(
            ch.send_with_delivery(&message).await.unwrap(),
            SendDelivery::Text
        );
    }

    #[test]
    fn test_user_allowed_wildcard() {
        let ch = DingTalkChannel::new(
            "id".into(),
            "secret".into(),
            "dingtalk_test_alias",
            Arc::new(|| vec!["*".into()]),
        );
        assert!(ch.is_user_allowed("anyone"));
    }

    #[test]
    fn test_user_allowed_specific() {
        let ch = DingTalkChannel::new(
            "id".into(),
            "secret".into(),
            "dingtalk_test_alias",
            Arc::new(|| vec!["user123".into()]),
        );
        assert!(ch.is_user_allowed("user123"));
        assert!(!ch.is_user_allowed("other"));
    }

    #[test]
    fn test_user_denied_empty() {
        let ch = DingTalkChannel::new(
            "id".into(),
            "secret".into(),
            "dingtalk_test_alias",
            Arc::new(Vec::new),
        );
        assert!(!ch.is_user_allowed("anyone"));
    }

    #[test]
    fn v2_allowed_users_fold_into_peer_groups() {
        // V2 `[channels.dingtalk].allowed_users` migrates into a synthesized
        // `[peer_groups.dingtalk_default]` block in V3. The wildcard sentinel
        // is filtered out during synthesis so only concrete usernames survive
        // as external peers.
        let v2_toml = r#"
schema_version = 2

[channels.dingtalk]
enabled = true
client_id = "app_id_123"
client_secret = "secret_456"
allowed_users = ["user1", "*"]
"#;
        let cfg = zeroclaw_config::migration::migrate_to_current(v2_toml)
            .expect("V2 dingtalk config migrates to V3");
        let dingtalk = cfg
            .channels
            .dingtalk
            .get("default")
            .expect("V2 dingtalk folds under alias `default`");
        assert_eq!(dingtalk.client_id, "app_id_123");
        assert_eq!(dingtalk.client_secret, "secret_456");

        let group = cfg
            .peer_groups
            .get("dingtalk_default")
            .expect("dingtalk allow-list synthesizes [peer_groups.dingtalk_default]");
        assert_eq!(group.channel, "dingtalk");
        let peers: Vec<&str> = group.external_peers.iter().map(|p| p.as_str()).collect();
        assert_eq!(peers, vec!["user1"]);
    }

    #[test]
    fn v2_no_allowed_users_synthesizes_no_peer_group() {
        // V2 dingtalk without `allowed_users` must not synthesize a peer group;
        // V3 leaves `peer_groups` empty rather than emitting an empty block.
        let v2_toml = r#"
schema_version = 2

[channels.dingtalk]
enabled = true
client_id = "id"
client_secret = "secret"
"#;
        let cfg = zeroclaw_config::migration::migrate_to_current(v2_toml)
            .expect("V2 dingtalk config without allowed_users migrates");
        assert!(
            !cfg.peer_groups.contains_key("dingtalk_default"),
            "no peer group synthesized when allowed_users is absent"
        );
    }

    #[test]
    fn parse_stream_data_supports_string_payload() {
        let frame = serde_json::json!({
            "data": "{\"text\":{\"content\":\"hello\"}}"
        });
        let parsed = DingTalkChannel::parse_stream_data(&frame).unwrap();
        assert_eq!(
            parsed.get("text").and_then(|v| v.get("content")),
            Some(&serde_json::json!("hello"))
        );
    }

    #[test]
    fn parse_stream_data_supports_object_payload() {
        let frame = serde_json::json!({
            "data": {"text": {"content": "hello"}}
        });
        let parsed = DingTalkChannel::parse_stream_data(&frame).unwrap();
        assert_eq!(
            parsed.get("text").and_then(|v| v.get("content")),
            Some(&serde_json::json!("hello"))
        );
    }

    #[test]
    fn extract_text_reads_speech_recognition_of_an_audio_message() {
        // Shape from DingTalk's robot message callback: a voice message
        // arrives as msgtype `audio` with DingTalk's transcript in
        // `content.recognition`.
        let data = serde_json::json!({
            "msgtype": "audio",
            "content": {
                "duration": 4000,
                "downloadCode": "dl-1",
                "recognition": "what is the weather today"
            },
            "senderStaffId": "staff-1",
        });
        assert_eq!(
            DingTalkChannel::extract_text(&data),
            "what is the weather today"
        );
    }

    #[tokio::test]
    async fn listener_forwards_text_of_a_rich_text_message() {
        time::timeout(TEST_TIMEOUT, async {
            let (mut channel, _gateway, socket) = mock_stream_gateway().await;
            channel.peer_resolver = Arc::new(|| vec!["*".to_string()]);
            let (tx, mut rx) = mpsc::channel::<ChannelMessage>(1);
            // Shape from DingTalk's robot message callback: text with an
            // inline picture arrives as msgtype `richText`, not `text`.
            let data = serde_json::json!({
                "msgtype": "richText",
                "content": {
                    "richText": [
                        {"text": "what is in"},
                        {"type": "picture", "downloadCode": "dl-1"},
                        {"text": "this picture?"}
                    ]
                },
                "senderStaffId": "staff-1",
                "conversationType": "1",
            });
            let frame = serde_json::json!({
                "type": "CALLBACK",
                "headers": {"topic": DINGTALK_BOT_CALLBACK_TOPIC, "messageId": "m-1"},
                "data": data.to_string(),
            });
            let peer = async {
                let (stream, _) = socket.accept().await.unwrap();
                let mut stream = accept_async(stream).await.unwrap();
                stream
                    .send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
                let message = rx.recv().await.expect("rich text message was dropped");
                assert_eq!(message.content, "what is in\nthis picture?");
                assert_eq!(message.sender, "staff-1");
                stream
            };
            tokio::select! {
                _ = peer => {}
                result = channel.listen(tx) => panic!("listener exited: {result:?}"),
            }
        })
        .await
        .expect("rich text message was not forwarded");
    }

    fn fake_session(conversation_type: &str, expires_at: u64) -> SessionWebhook {
        SessionWebhook {
            conversation_id: "cid-9".into(),
            conversation_type: conversation_type.into(),
            sender_staff_id: "12345678901234567890".into(),
            session_webhook: "https://example.invalid/hook?session=x".into(),
            expires_at,
        }
    }

    #[test]
    fn fallback_target_selects_oto_or_group() {
        // Private session -> oTo by staff id; group session -> group
        // send by conversation id, when the recipient identifies it.
        assert_eq!(
            fallback_target(Some(&fake_session("1", u64::MAX)), "12345678901234567890"),
            FallbackTarget::Oto("12345678901234567890".into())
        );
        assert_eq!(
            fallback_target(Some(&fake_session("2", u64::MAX)), "cid-9"),
            FallbackTarget::Group("cid-9".into())
        );
        // No session on record (cron announce first / after restart):
        // numeric staff id -> oTo, conversation id -> group.
        assert_eq!(
            fallback_target(None, "12345678901234567890"),
            FallbackTarget::Oto("12345678901234567890".into())
        );
        assert_eq!(
            fallback_target(None, "cid-group"),
            FallbackTarget::Group("cid-group".into())
        );
    }

    #[test]
    fn group_session_never_routes_private_announce_to_group() {
        // Person last spoke in a group; a private cron announce to
        // their staff id must stay private even if that group session
        // is what the lookup returned.
        let group = fake_session("2", u64::MAX);
        assert_eq!(
            fallback_target(Some(&group), "12345678901234567890"),
            FallbackTarget::Oto("12345678901234567890".into())
        );
        assert_eq!(
            fallback_target(Some(&group), "user:12345678901234567890"),
            FallbackTarget::Oto("12345678901234567890".into())
        );
    }

    #[test]
    fn non_numeric_staff_id_after_restart_is_private() {
        // senderStaffId is not guaranteed numeric; with no session on
        // record it must go to oTo batchSend, not the group endpoint.
        assert_eq!(
            fallback_target(None, "staff-1"),
            FallbackTarget::Oto("staff-1".into())
        );
        // Explicit prefixes override format guessing both ways.
        assert_eq!(
            fallback_target(None, "user:cid-lookalike"),
            FallbackTarget::Oto("cid-lookalike".into())
        );
        assert_eq!(
            fallback_target(None, "group:12345"),
            FallbackTarget::Group("12345".into())
        );
    }

    #[test]
    fn session_webhook_expiry_boundary() {
        let entry = fake_session("1", 1_000);
        assert!(!entry.is_expired(999));
        assert!(entry.is_expired(1_000));
        assert!(entry.is_expired(1_000 + SESSION_WEBHOOK_TTL_SECS));
    }

    /// Cron announce hours after the last inbound (session webhook long
    /// expired): Open API oTo batchSend is the primary path and the
    /// webhook is not touched at all.
    #[tokio::test]
    async fn open_api_is_primary_and_webhook_untouched() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/hook"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/v1.0/oauth2/accessToken"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accessToken": "tok", "expireIn": 7200
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path(
                "/v1.0/robot/oToMessages/batchSend",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"processQueryKey": "k"})),
            )
            .mount(&server)
            .await;
        let mut ch = DingTalkChannel::new(
            "robot-code".into(),
            "secret".into(),
            "test",
            Arc::new(Vec::new),
        );
        ch.api_base = Some(server.uri());
        let mut entry = fake_session("1", now_unix() + 3600);
        entry.session_webhook = format!("{}/hook", server.uri());
        ch.session_webhooks
            .write()
            .await
            .insert("12345678901234567890".to_string(), entry);
        ch.send(&SendMessage::new("cron result", "12345678901234567890"))
            .await
            .expect("open api delivers");
        let requests = server.received_requests().await.unwrap();
        let paths: Vec<&str> = requests.iter().map(|r| r.url.path()).collect();
        assert_eq!(
            paths,
            [
                "/v1.0/oauth2/accessToken",
                "/v1.0/robot/oToMessages/batchSend"
            ]
        );
        let oto: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(oto["robotCode"], "robot-code");
        assert_eq!(oto["userIds"][0], "12345678901234567890");
        assert_eq!(oto["msgKey"], "sampleMarkdown");
    }

    /// Open API rejected (e.g. robot scope not approved): a fresh
    /// session webhook still delivers the in-conversation reply.
    #[tokio::test]
    async fn open_api_failure_falls_back_to_fresh_webhook() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/v1.0/oauth2/accessToken"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accessToken": "tok", "expireIn": 7200
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/v1.0/robot/groupMessages/send"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/hook"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let mut ch = DingTalkChannel::new(
            "robot-code".into(),
            "secret".into(),
            "test",
            Arc::new(Vec::new),
        );
        ch.api_base = Some(server.uri());
        let mut entry = fake_session("2", now_unix() + 3600);
        entry.session_webhook = format!("{}/hook", server.uri());
        ch.session_webhooks
            .write()
            .await
            .insert("cid-9".to_string(), entry);
        ch.send(&SendMessage::new("reply", "cid-9"))
            .await
            .expect("webhook fallback delivers");
    }

    /// Open API HTTP 200 with an unreadable body is a failure, not a
    /// success: the fresh session webhook fallback must still run.
    #[tokio::test]
    async fn open_api_unreadable_body_falls_back_to_webhook() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/v1.0/oauth2/accessToken"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accessToken": "tok", "expireIn": 7200
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path(
                "/v1.0/robot/oToMessages/batchSend",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/hook"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let mut ch = DingTalkChannel::new(
            "robot-code".into(),
            "secret".into(),
            "test",
            Arc::new(Vec::new),
        );
        ch.api_base = Some(server.uri());
        let mut entry = fake_session("1", now_unix() + 3600);
        entry.session_webhook = format!("{}/hook", server.uri());
        ch.session_webhooks
            .write()
            .await
            .insert("12345678901234567890".to_string(), entry);
        ch.send(&SendMessage::new("reply", "12345678901234567890"))
            .await
            .expect("webhook fallback delivers after unreadable open api body");
        let requests = server.received_requests().await.unwrap();
        let paths: Vec<&str> = requests.iter().map(|r| r.url.path()).collect();
        assert!(
            paths.contains(&"/hook"),
            "webhook fallback must run, got {paths:?}"
        );
    }

    #[test]
    fn explicit_prefix_overrides_cached_conflicting_session() {
        // Cached group session, destination explicitly private with
        // the same id: explicit type wins, target stays oTo.
        let group = fake_session("2", u64::MAX);
        assert_eq!(
            fallback_target(Some(&group), "user:cid-9"),
            FallbackTarget::Oto("cid-9".into())
        );
        assert!(!session_matches_target(
            &group,
            &FallbackTarget::Oto("cid-9".into()),
            "cid-9"
        ));
        // Symmetric: cached private session, destination explicitly
        // group with the staff id.
        let private = fake_session("1", u64::MAX);
        assert_eq!(
            fallback_target(Some(&private), "group:12345678901234567890"),
            FallbackTarget::Group("12345678901234567890".into())
        );
        assert!(!session_matches_target(
            &private,
            &FallbackTarget::Group("12345678901234567890".into()),
            "12345678901234567890"
        ));
        // Matching sessions still serve as fallback.
        assert!(session_matches_target(
            &group,
            &FallbackTarget::Group("cid-9".into()),
            "cid-9"
        ));
        assert!(session_matches_target(
            &private,
            &FallbackTarget::Oto("12345678901234567890".into()),
            "12345678901234567890"
        ));
    }

    /// Maintainer blocking case end to end: cached group session +
    /// `user:<groupId>` destination. Private Open API delivery
    /// fails; neither the group endpoint nor the group session
    /// webhook may receive the message — the send fails safely.
    #[tokio::test]
    async fn explicit_user_prefix_never_reaches_cached_group() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/v1.0/oauth2/accessToken"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accessToken": "tok", "expireIn": 7200
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path(
                "/v1.0/robot/oToMessages/batchSend",
            ))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/v1.0/robot/groupMessages/send"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/hook"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let mut ch = DingTalkChannel::new(
            "robot-code".into(),
            "secret".into(),
            "test",
            Arc::new(Vec::new),
        );
        ch.api_base = Some(server.uri());
        let mut entry = fake_session("2", now_unix() + 3600);
        entry.session_webhook = format!("{}/hook", server.uri());
        ch.session_webhooks
            .write()
            .await
            .insert("cid-9".to_string(), entry);
        ch.send(&SendMessage::new("private reminder", "user:cid-9"))
            .await
            .expect_err("private delivery fails safely");
        let requests = server.received_requests().await.unwrap();
        let paths: Vec<&str> = requests.iter().map(|r| r.url.path()).collect();
        assert!(
            paths.contains(&"/v1.0/robot/oToMessages/batchSend"),
            "private endpoint attempted, got {paths:?}"
        );
        assert!(
            !paths.contains(&"/v1.0/robot/groupMessages/send"),
            "group endpoint must not receive it, got {paths:?}"
        );
        assert!(
            !paths.contains(&"/hook"),
            "group webhook must not receive it, got {paths:?}"
        );
    }

    /// Symmetric end to end: cached private session +
    /// `group:<staffId>` destination; group delivery fails and the
    /// private webhook must not receive the message.
    #[tokio::test]
    async fn explicit_group_prefix_never_reaches_cached_private() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/v1.0/oauth2/accessToken"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accessToken": "tok", "expireIn": 7200
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/v1.0/robot/groupMessages/send"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path(
                "/v1.0/robot/oToMessages/batchSend",
            ))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/hook"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let mut ch = DingTalkChannel::new(
            "robot-code".into(),
            "secret".into(),
            "test",
            Arc::new(Vec::new),
        );
        ch.api_base = Some(server.uri());
        let mut entry = fake_session("1", now_unix() + 3600);
        entry.session_webhook = format!("{}/hook", server.uri());
        ch.session_webhooks
            .write()
            .await
            .insert("12345678901234567890".to_string(), entry);
        ch.send(&SendMessage::new(
            "group reminder",
            "group:12345678901234567890",
        ))
        .await
        .expect_err("group delivery fails safely");
        let requests = server.received_requests().await.unwrap();
        let paths: Vec<&str> = requests.iter().map(|r| r.url.path()).collect();
        assert!(
            paths.contains(&"/v1.0/robot/groupMessages/send"),
            "group endpoint attempted, got {paths:?}"
        );
        assert!(
            !paths.contains(&"/v1.0/robot/oToMessages/batchSend"),
            "private endpoint must not receive it, got {paths:?}"
        );
        assert!(
            !paths.contains(&"/hook"),
            "private webhook must not receive it, got {paths:?}"
        );
    }

    #[test]
    fn resolve_chat_id_handles_numeric_group_conversation_type() {
        let data = serde_json::json!({
            "conversationType": 2,
            "conversationId": "cid-group",
        });
        let chat_id = DingTalkChannel::resolve_chat_id(&data, "staff-1");
        assert_eq!(chat_id, "cid-group");
    }
}
