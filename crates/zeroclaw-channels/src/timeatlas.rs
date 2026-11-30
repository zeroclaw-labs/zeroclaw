//! Time Atlas channel: the user's chat in the Time Atlas app, answered by
//! this agent.
//!
//! The channel long polls the Time Atlas proxy for the user's messages with
//! a token that `time-atlas-skills/setup_zeroclaw.py` trades a code from the
//! app for, and posts the answers back to it as events. The proxy is the
//! same one the OpenClaw Time Atlas channel speaks to, with the same
//! protocol:
//!
//! - `GET /agent/poll` answers within half a minute with the messages
//!   waiting, each `{id, text, timestamp}` (Unix milliseconds).
//! - `POST /agent/events` takes `{events: [...]}`, each `{type, replyTo}`
//!   with `type` one of `typing` (and `on`), `text` (and `text`), `done` or
//!   `error` (and `text`). An answer ends with `done`; text for a message
//!   already answered, or for none, reaches the user as something the agent
//!   says on its own.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use zeroclaw_api::channel::{Channel, ChannelMessage, SendMessage};

/// The one person on the other end: the Time Atlas user who paired. The
/// proxy hands over only their messages, so there is nobody else to tell
/// apart.
pub const TIMEATLAS_USER: &str = "timeatlas-user";

/// Longer than the proxy holds a poll open.
const POLL_TIMEOUT: Duration = Duration::from_secs(40);
const EVENTS_TIMEOUT: Duration = Duration::from_secs(30);
const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// A chat message from the Time Atlas app, as the proxy hands it over.
#[derive(Debug, Deserialize)]
struct ProxyMessage {
    id: String,
    text: String,
    /// Unix milliseconds.
    #[serde(default)]
    timestamp: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct PollResponse {
    #[serde(default)]
    messages: Vec<ProxyMessage>,
}

/// The Time Atlas app's chat, through the Time Atlas proxy.
pub struct TimeAtlasChannel {
    proxy_url: String,
    token: String,
    /// The alias key under `[channels.timeatlas.<alias>]`.
    alias: String,
    /// Whether the last poll reached the proxy and was let in.
    polling: AtomicBool,
}

impl TimeAtlasChannel {
    pub fn new(proxy_url: String, token: String, alias: impl Into<String>) -> Self {
        Self {
            proxy_url: proxy_url.trim_end_matches('/').to_string(),
            token,
            alias: alias.into(),
            polling: AtomicBool::new(false),
        }
    }

    fn http_client(&self) -> reqwest::Client {
        zeroclaw_config::schema::build_runtime_proxy_client("channel.timeatlas")
    }

    async fn poll(&self) -> anyhow::Result<Vec<ProxyMessage>> {
        let resp = self
            .http_client()
            .get(format!("{}/agent/poll", self.proxy_url))
            .bearer_auth(&self.token)
            .timeout(POLL_TIMEOUT)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Time Atlas poll failed ({status}): {body}");
        }
        Ok(resp.json::<PollResponse>().await?.messages)
    }

    /// Tells the proxy what the agent says.
    async fn post(&self, events: Value) -> anyhow::Result<()> {
        let resp = self
            .http_client()
            .post(format!("{}/agent/events", self.proxy_url))
            .bearer_auth(&self.token)
            .timeout(EVENTS_TIMEOUT)
            .json(&json!({ "events": events }))
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Time Atlas events failed ({status}): {body}");
        }
        Ok(())
    }

    fn to_channel_message(&self, message: ProxyMessage) -> ChannelMessage {
        let timestamp = message.timestamp.map_or_else(
            || {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
            },
            |millis| millis / 1000,
        );
        ChannelMessage {
            id: message.id.clone(),
            sender: TIMEATLAS_USER.to_string(),
            // Answers go to the message, for the proxy to stream them to the
            // chat that asked.
            reply_target: message.id,
            content: message.text,
            channel: "timeatlas".to_string(),
            channel_alias: Some(self.alias.clone()),
            timestamp,
            explicitly_addressed: true,
            ..Default::default()
        }
    }
}

impl ::zeroclaw_api::attribution::Attributable for TimeAtlasChannel {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Channel(
            ::zeroclaw_api::attribution::ChannelKind::TimeAtlas,
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[async_trait]
impl Channel for TimeAtlasChannel {
    fn name(&self) -> &str {
        "timeatlas"
    }

    /// Answers the message the recipient names, and ends the answer. A
    /// second message for it, or one for no message at all such as a
    /// heartbeat, reaches the user as something the agent says on its own.
    async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
        let reply_to = message.recipient.as_str();
        if reply_to.is_empty() || reply_to == TIMEATLAS_USER {
            return self
                .post(json!([{ "type": "text", "text": message.content }]))
                .await;
        }
        self.post(json!([
            { "type": "text", "replyTo": reply_to, "text": message.content },
            { "type": "typing", "replyTo": reply_to, "on": false },
            { "type": "done", "replyTo": reply_to },
        ]))
        .await
    }

    async fn listen(&self, tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "polling the Time Atlas proxy"
        );
        let mut backoff = MIN_BACKOFF;
        loop {
            let messages = match self.poll().await {
                Ok(messages) => {
                    self.polling.store(true, Ordering::Relaxed);
                    backoff = MIN_BACKOFF;
                    messages
                }
                Err(e) => {
                    self.polling.store(false, Ordering::Relaxed);
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{e:#}")})),
                        "Time Atlas poll failed"
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
            };
            for message in messages {
                if message.text.trim().is_empty() {
                    continue;
                }
                // The proxy tells the app the agent is on it, until the
                // answer is done.
                if let Err(e) = self
                    .post(json!([{ "type": "typing", "replyTo": message.id, "on": true }]))
                    .await
                {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{e:#}")})),
                        "could not tell Time Atlas the agent is typing"
                    );
                }
                if tx.send(self.to_channel_message(message)).await.is_err() {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                        "message channel closed"
                    );
                    return Ok(());
                }
            }
        }
    }

    async fn health_check(&self) -> bool {
        self.polling.load(Ordering::Relaxed)
    }

    async fn start_typing(&self, recipient: &str) -> anyhow::Result<()> {
        if recipient.is_empty() || recipient == TIMEATLAS_USER {
            return Ok(());
        }
        self.post(json!([{ "type": "typing", "replyTo": recipient, "on": true }]))
            .await
    }

    async fn stop_typing(&self, recipient: &str) -> anyhow::Result<()> {
        if recipient.is_empty() || recipient == TIMEATLAS_USER {
            return Ok(());
        }
        self.post(json!([{ "type": "typing", "replyTo": recipient, "on": false }]))
            .await
    }

    fn is_direct_message(&self, _msg: &ChannelMessage) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel() -> TimeAtlasChannel {
        TimeAtlasChannel::new("https://ai.timeatlas.app/".into(), "tok".into(), "default")
    }

    #[test]
    fn proxy_url_trailing_slash_stripped() {
        assert_eq!(channel().proxy_url, "https://ai.timeatlas.app");
    }

    #[test]
    fn name_is_timeatlas() {
        assert_eq!(channel().name(), "timeatlas");
    }

    #[test]
    fn poll_response_parses_messages() {
        let parsed: PollResponse = serde_json::from_str(
            r#"{"messages":[{"id":"m1","text":"hello","timestamp":1700000000123}]}"#,
        )
        .unwrap();
        assert_eq!(parsed.messages.len(), 1);
        let message = channel().to_channel_message(parsed.messages.into_iter().next().unwrap());
        assert_eq!(message.id, "m1");
        assert_eq!(message.reply_target, "m1");
        assert_eq!(message.sender, TIMEATLAS_USER);
        assert_eq!(message.content, "hello");
        assert_eq!(message.channel, "timeatlas");
        assert_eq!(message.channel_alias.as_deref(), Some("default"));
        assert_eq!(message.timestamp, 1_700_000_000);
    }

    #[test]
    fn poll_response_without_messages_is_empty() {
        let parsed: PollResponse = serde_json::from_str("{}").unwrap();
        assert!(parsed.messages.is_empty());
    }

    #[tokio::test]
    async fn unhealthy_until_polled() {
        assert!(!channel().health_check().await);
    }
}
