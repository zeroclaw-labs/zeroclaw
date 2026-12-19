use anyhow::Context;
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::time::{self, Instant as TokioInstant};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;
use zeroclaw_api::channel::{Channel, ChannelMessage, ListenerHealth, SendMessage};
use zeroclaw_config::schema::ProxiedWsStream;

const DINGTALK_BOT_CALLBACK_TOPIC: &str = "/v1.0/im/bot/messages/get";

/// Emotion feedback names, mirroring the Ekko/Hermes convention: mark the
/// inbound message 🤔Thinking on receipt, swap to 🥳Done after the reply.
const EMOTION_THINKING: &str = "🤔Thinking";
const EMOTION_DONE: &str = "🥳Done";

type TokenCache = Arc<Mutex<Option<(String, std::time::Instant)>>>;

/// Fetch (and cache) a DingTalk access token. Best-effort: None on failure.
async fn dingtalk_access_token(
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
    let resp = client
        .post("https://api.dingtalk.com/v1.0/oauth2/accessToken")
        .json(&serde_json::json!({"appKey": client_id, "appSecret": client_secret}))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .ok()?;
    let data: serde_json::Value = resp.json().await.ok()?;
    let token = data.get("accessToken")?.as_str()?.to_string();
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
    let Some(token) = dingtalk_access_token(&client, &client_id, &client_secret, &cache).await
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
    session_webhooks: Arc<RwLock<HashMap<String, String>>>,
    /// Last inbound (msgId, conversationId) per chat/sender key, for
    /// emotion feedback on the original message.
    last_inbound: Arc<RwLock<HashMap<String, (String, String)>>>,
    /// Cached DingTalk access token for emotion API calls.
    token_cache: TokenCache,
    /// Per-channel proxy URL override.
    proxy_url: Option<String>,
    /// Tracks receive deadlines and exits of this handle's supervised listener.
    stream_liveness: Mutex<StreamLiveness>,
    #[cfg(test)]
    gateway_url: Option<String>,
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
            last_inbound: Arc::new(RwLock::new(HashMap::new())),
            token_cache: Arc::new(Mutex::new(None)),
            proxy_url: None,
            stream_liveness: Mutex::new(StreamLiveness::Pending),
            #[cfg(test)]
            gateway_url: None,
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

    /// Spawn best-effort 🤔Thinking on the inbound message. Fresh messages
    /// occasionally race the emotion API, so retry briefly.
    fn spawn_mark_thinking(&self, msg_id: String, conversation_id: String) {
        let client = self.http_client();
        let client_id = self.client_id.clone();
        let client_secret = self.client_secret.clone();
        let cache = self.token_cache.clone();
        ::zeroclaw_spawn::spawn!(async move {
            for delay_ms in [0u64, 400, 1200] {
                if delay_ms > 0 {
                    time::sleep(Duration::from_millis(delay_ms)).await;
                }
                if dingtalk_emotion_call(
                    client.clone(),
                    client_id.clone(),
                    client_secret.clone(),
                    cache.clone(),
                    "reply",
                    EMOTION_THINKING,
                    &msg_id,
                    &conversation_id,
                )
                .await
                {
                    return;
                }
            }
        });
    }

    /// Spawn best-effort swap: recall 🤔Thinking, then reply 🥳Done.
    fn spawn_mark_done(&self, msg_id: String, conversation_id: String) {
        let client = self.http_client();
        let client_id = self.client_id.clone();
        let client_secret = self.client_secret.clone();
        let cache = self.token_cache.clone();
        ::zeroclaw_spawn::spawn!(async move {
            dingtalk_emotion_call(
                client.clone(),
                client_id.clone(),
                client_secret.clone(),
                cache.clone(),
                "recall",
                EMOTION_THINKING,
                &msg_id,
                &conversation_id,
            )
            .await;
            dingtalk_emotion_call(
                client,
                client_id,
                client_secret,
                cache,
                "reply",
                EMOTION_DONE,
                &msg_id,
                &conversation_id,
            )
            .await;
        });
    }

    fn parse_stream_data(frame: &serde_json::Value) -> Option<serde_json::Value> {
        match frame.get("data") {
            Some(serde_json::Value::String(raw)) => serde_json::from_str(raw).ok(),
            Some(serde_json::Value::Object(_)) => frame.get("data").cloned(),
            _ => None,
        }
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
        let webhooks = self.session_webhooks.read().await;
        let webhook_url = webhooks.get(&message.recipient).cloned().ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "recipient": message.recipient,
                        "reason": "no_session_webhook",
                    })),
                "dingtalk: no session webhook for recipient"
            );
            anyhow::Error::msg(format!(
                "No session webhook found for chat {}. \
                 The user must send a message first to establish a session.",
                message.recipient
            ))
        })?;
        drop(webhooks);

        let title = message.subject.as_deref().unwrap_or("ZeroClaw");
        let body = serde_json::json!({
            "msgtype": "markdown",
            "markdown": {
                "title": title,
                "text": message.content,
            }
        });

        // The session webhook URL carries the session's access token in its
        // query, and a reqwest transport error repeats the URL. A failed send
        // is logged and handed to the model, so the URL is stripped first.
        let resp = self
            .http_client()
            .post(webhook_url)
            .json(&body)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;

        crate::util::ensure_success(resp, "webhook reply").await?;

        // Reply delivered: swap 🤔Thinking for 🥳Done on the original
        // message (best-effort, spawned).
        if let Some((msg_id, conversation_id)) = self
            .last_inbound
            .read()
            .await
            .get(&message.recipient)
            .cloned()
        {
            self.spawn_mark_done(msg_id, conversation_id);
        }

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
                    let content = data
                        .get("text")
                        .and_then(|t| t.get("content"))
                        .and_then(|c| c.as_str())
                        .unwrap_or("")
                        .trim();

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

                    // Store session webhook for later replies
                    if let Some(webhook) = data.get("sessionWebhook").and_then(|w| w.as_str()) {
                        let webhook = webhook.to_string();
                        let mut webhooks =
                            time::timeout_at(stall_deadline, self.session_webhooks.write())
                                .await
                                .context("DingTalk session webhook update timed out")?;
                        // Use both keys so reply routing works for both group and private flows.
                        webhooks.insert(chat_id.clone(), webhook.clone());
                        webhooks.insert(sender_id.to_string(), webhook);
                    }

                    // Emotion feedback: remember the raw msgId/conversationId
                    // and mark 🤔Thinking (best-effort, spawned).
                    if let (Some(msg_id), Some(conversation_id)) = (
                        data.get("msgId").and_then(|m| m.as_str()),
                        data.get("conversationId").and_then(|c| c.as_str()),
                    ) {
                        let pair = (msg_id.to_string(), conversation_id.to_string());
                        {
                            let mut inbound = self.last_inbound.write().await;
                            inbound.insert(chat_id.clone(), pair.clone());
                            inbound.insert(sender_id.to_string(), pair.clone());
                        }
                        self.spawn_mark_thinking(pair.0, pair.1);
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
                        id: Uuid::new_v4().to_string(),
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
        ch.session_webhooks
            .write()
            .await
            .insert("chat-1".to_string(), url);

        let err = ch
            .send(&SendMessage::new("hello", "chat-1"))
            .await
            .expect_err("the server closes the connection");
        let chain = format!("{err:#}");
        assert!(
            chain.contains("error sending request"),
            "expected a transport error, got {chain}"
        );
        for rendered in [format!("{err}"), chain, format!("{err:?}")] {
            assert!(
                !rendered.contains(SESSION),
                "transport error carries the session webhook URL: {rendered}"
            );
        }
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
    fn resolve_chat_id_handles_numeric_group_conversation_type() {
        let data = serde_json::json!({
            "conversationType": 2,
            "conversationId": "cid-group",
        });
        let chat_id = DingTalkChannel::resolve_chat_id(&data, "staff-1");
        assert_eq!(chat_id, "cid-group");
    }
}
