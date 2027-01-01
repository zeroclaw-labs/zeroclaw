//! Gmail Pub/Sub push notification channel.

use anyhow::Result;
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, mpsc};

use zeroclaw_api::channel::{Channel, ChannelMessage, SendMessage};

pub use zeroclaw_config::scattered_types::GmailPushConfig;

// ── Pub/Sub notification payload ─────────────────────────────────

/// The outer JSON envelope that Google Pub/Sub POSTs to the push endpoint.
#[derive(Debug, Deserialize, Serialize)]
pub struct PubSubEnvelope {
    pub message: PubSubMessage,
    /// Subscription name (informational).
    #[serde(default)]
    pub subscription: String,
}

/// A single Pub/Sub message inside the envelope.
#[derive(Debug, Deserialize, Serialize)]
pub struct PubSubMessage {
    /// Base64-encoded JSON data from Gmail.
    pub data: String,
    /// Pub/Sub message ID.
    #[serde(default, rename = "messageId")]
    pub message_id: String,
    /// Publish timestamp (RFC 3339).
    #[serde(default, rename = "publishTime")]
    pub publish_time: String,
}

// Gmail sends decimal strings. Keep accepting integer IDs from existing senders.
fn deserialize_history_id<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum HistoryId {
        Number(u64),
        Decimal(String),
    }

    match HistoryId::deserialize(deserializer)? {
        HistoryId::Number(id) => Ok(id),
        HistoryId::Decimal(text) if text.bytes().all(|b| b.is_ascii_digit()) => {
            text.parse().map_err(serde::de::Error::custom)
        }
        HistoryId::Decimal(_) => Err(serde::de::Error::custom(
            "expected a decimal Gmail history ID",
        )),
    }
}

/// The decoded payload inside `PubSubMessage.data`.
#[derive(Debug, Deserialize, Serialize)]
pub struct GmailNotification {
    /// Email address of the affected mailbox.
    #[serde(rename = "emailAddress")]
    pub email_address: String,
    /// History ID to use as `startHistoryId` for incremental sync.
    #[serde(rename = "historyId", deserialize_with = "deserialize_history_id")]
    pub history_id: u64,
}

// ── Gmail API response types ─────────────────────────────────────

/// Response from `GET /gmail/v1/users/me/history`.
pub type HistoryResponse = HistoryPage<HistoryRecord>;

/// A page of Gmail history with a typed change record.
#[derive(Debug, Deserialize)]
pub struct HistoryPage<Record> {
    pub history: Option<Vec<Record>>,
    #[serde(
        default,
        rename = "historyId",
        deserialize_with = "deserialize_history_id"
    )]
    pub history_id: u64,
    #[serde(default, rename = "nextPageToken")]
    pub next_page_token: Option<String>,
}

/// A single history record containing messages added to the mailbox.
#[derive(Debug, Deserialize)]
pub struct HistoryRecord {
    #[serde(default, rename = "messagesAdded")]
    pub messages_added: Vec<MessageAdded>,
}

#[derive(Deserialize)]
struct DeliveryRecord {
    #[serde(flatten)]
    additions: HistoryRecord,
    #[serde(default, rename = "messagesDeleted")]
    deletions: Vec<DeletedMessage>,
}

#[derive(Deserialize)]
struct DeletedMessage {
    message: MessageRef,
}

#[derive(Default)]
struct MailboxChanges {
    added: Vec<String>,
    deleted: HashSet<String>,
    terminal: u64,
}

/// Wrapper for a newly added message reference.
#[derive(Debug, Deserialize)]
pub struct MessageAdded {
    pub message: MessageRef,
}

/// Minimal message reference returned by the history API.
#[derive(Debug, Deserialize)]
pub struct MessageRef {
    pub id: String,
    #[serde(default, rename = "threadId")]
    pub thread_id: String,
}

/// Full message returned by `GET /gmail/v1/users/me/messages/{id}`.
#[derive(Debug, Deserialize)]
pub struct GmailMessage {
    pub id: String,
    #[serde(default, rename = "threadId")]
    pub thread_id: String,
    #[serde(default)]
    pub snippet: String,
    pub payload: Option<MessagePayload>,
    #[serde(default, rename = "internalDate")]
    pub internal_date: String,
}

#[derive(Deserialize)]
struct DeliveryMessage {
    #[serde(default, rename = "labelIds")]
    label_ids: Vec<String>,
    #[serde(flatten)]
    message: GmailMessage,
}

/// Message payload with headers and parts.
#[derive(Debug, Deserialize)]
pub struct MessagePayload {
    #[serde(default)]
    pub headers: Vec<MessageHeader>,
    pub body: Option<MessageBody>,
    #[serde(default)]
    pub parts: Vec<MessagePart>,
    #[serde(default, rename = "mimeType")]
    pub mime_type: String,
}

/// A single email header (name/value pair).
#[derive(Debug, Deserialize)]
pub struct MessageHeader {
    pub name: String,
    pub value: String,
}

/// Message body with optional base64-encoded data.
#[derive(Debug, Deserialize)]
pub struct MessageBody {
    #[serde(default)]
    pub data: Option<String>,
    #[serde(default)]
    pub size: u64,
}

/// A MIME part of a multipart message.
#[derive(Debug, Deserialize)]
pub struct MessagePart {
    #[serde(default, rename = "mimeType")]
    pub mime_type: String,
    pub body: Option<MessageBody>,
    #[serde(default)]
    pub parts: Vec<MessagePart>,
    #[serde(default)]
    pub filename: String,
}

/// Response from `POST /gmail/v1/users/me/watch`.
#[derive(Debug, Deserialize)]
pub struct WatchResponse {
    #[serde(
        default,
        rename = "historyId",
        deserialize_with = "deserialize_history_id"
    )]
    pub history_id: u64,
    #[serde(default)]
    pub expiration: String,
}

// ── Channel implementation ───────────────────────────────────────

/// The daemon's view of the current Gmail listeners. Dropping a retired
/// supervisor does not clear a successor that has already published.
#[derive(Clone, Default)]
pub struct GmailPushDirectory {
    checkpoints: Arc<Checkpoints>,
    current: Arc<std::sync::Mutex<std::sync::Weak<GmailPushGeneration>>>,
}

#[derive(Default)]
pub struct GmailPushGeneration {
    checkpoints: Arc<Checkpoints>,
    channels:
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Weak<GmailPushChannel>>>,
}

/// Mailbox identity excludes the delivery credential. Rotating that credential
/// changes who may notify the listener, but leaves Gmail's history intact.
#[derive(Eq, Hash, PartialEq)]
struct MailboxKey {
    alias: String,
    owner: String,
    topic: String,
    labels: Vec<String>,
    token_digest: [u8; 32],
}

impl MailboxKey {
    fn new(alias: &str, owner: &str, config: &GmailPushConfig) -> Self {
        use sha2::{Digest, Sha256};
        Self {
            alias: alias.to_owned(),
            owner: owner.to_owned(),
            topic: config.topic.clone(),
            labels: config.label_filter.clone(),
            token_digest: Sha256::digest(config.oauth_token.as_bytes()).into(),
        }
    }
}

type Checkpoints = std::collections::HashMap<MailboxKey, Arc<Mutex<DeliveryHistory>>>;

impl GmailPushDirectory {
    /// Keep a checkpoint only for a continuously enabled, identically bound
    /// mailbox. Each daemon iteration starts with a fresh routing directory.
    #[must_use]
    pub fn for_reload(&self, config: &zeroclaw_config::schema::Config) -> Self {
        let mut checkpoints = Checkpoints::new();
        for (alias, mailbox) in &config.channels.gmail_push {
            if !mailbox.enabled || mailbox.oauth_token.is_empty() {
                continue;
            }
            if let Some(owner) = config.agent_for_channel(&format!("gmail_push.{alias}")) {
                let key = MailboxKey::new(alias, owner, mailbox);
                let history = self.checkpoints.get(&key).cloned().unwrap_or_default();
                checkpoints.insert(key, history);
            }
        }
        Self {
            current: Arc::default(),
            checkpoints: Arc::new(checkpoints),
        }
    }

    #[must_use]
    pub fn generation(&self) -> Arc<GmailPushGeneration> {
        Arc::new(GmailPushGeneration {
            channels: std::sync::Mutex::default(),
            checkpoints: Arc::clone(&self.checkpoints),
        })
    }

    /// Switch routes only once this supervisor has committed its prepared channels.
    pub fn publish(&self, next: &Arc<GmailPushGeneration>) {
        *self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(next);
    }

    #[must_use]
    pub fn get(&self, alias: &str) -> Option<Arc<GmailPushChannel>> {
        let current = self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let generation = current.upgrade()?;
        generation
            .channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(alias)
            .and_then(std::sync::Weak::upgrade)
    }
}

impl GmailPushGeneration {
    /// Publish the same object that the channel supervisor will start.
    pub fn register(
        &self,
        mut channel: GmailPushChannel,
        owner: Option<&str>,
    ) -> Arc<GmailPushChannel> {
        if let Some(owner) = owner
            && let Some(history) =
                self.checkpoints
                    .get(&MailboxKey::new(&channel.alias, owner, &channel.config))
        {
            channel.history = Arc::clone(history);
        }
        channel.registered_owner = owner.map(str::to_owned);
        let channel = Arc::new(channel);
        self.channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(channel.alias.clone(), Arc::downgrade(&channel));
        channel
    }
}

#[derive(Default)]
struct DeliveryHistory {
    committed: u64,
    // Keep accepted IDs across a failed or cancelled batch until its cursor commits.
    accepted: Option<HashSet<String>>,
}

struct GmailDeliveryRequest {
    notification: GmailNotification,
    done: tokio::sync::oneshot::Sender<Result<()>>,
}

pub struct GmailPushChannel {
    pub config: GmailPushConfig,
    /// The alias key under `[channels.gmail.<alias>]` this handle is
    /// bound to. Used to scope peer-group writes and resolver lookups.
    pub alias: String,
    /// Resolves inbound external peers from canonical state at message-time.
    /// No cache (see AGENTS.md "Single Source Of Truth").
    pub peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    http: Client,
    registered_owner: Option<String>,
    history: Arc<Mutex<DeliveryHistory>>,
    active_listener: Mutex<Option<mpsc::Sender<GmailDeliveryRequest>>>,
    api_root: String,
    /// Sender half injected by the gateway to forward webhook-received messages.
    pub tx: Arc<Mutex<Option<mpsc::Sender<ChannelMessage>>>>,
}

impl GmailPushChannel {
    /// The supervisor binding for this listener stays fixed until replacement.
    #[must_use]
    pub fn registered_owner(&self) -> Option<&str> {
        self.registered_owner.as_deref()
    }

    pub fn new(
        config: GmailPushConfig,
        alias: impl Into<String>,
        peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) -> Self {
        let http = zeroclaw_config::schema::apply_runtime_proxy_to_builder(
            Client::builder().timeout(Duration::from_secs(30)),
            "channel.gmail_push",
        )
        .build()
        .expect("failed to build HTTP client");
        Self {
            config,
            alias: alias.into(),
            peer_resolver,
            http,
            registered_owner: None,
            history: Arc::default(),
            active_listener: Mutex::new(None),
            api_root: "https://gmail.googleapis.com/gmail/v1/users/me".into(),
            tx: Arc::new(Mutex::new(None)),
        }
    }

    /// Point a synthetic test mailbox at a loopback fixture.
    #[cfg(feature = "test-util")]
    #[must_use]
    pub fn with_test_mailbox(mut self, address: std::net::SocketAddr) -> Self {
        assert!(address.ip().is_loopback());
        self.api_root = format!("http://{address}");
        self
    }

    /// Register a Gmail watch subscription via `POST /gmail/v1/users/me/watch`.
    pub async fn register_watch(&self) -> Result<WatchResponse> {
        let token = self.config.oauth_token.clone();
        if token.is_empty() {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                "Gmail OAuth token is not configured"
            );
            anyhow::bail!("Gmail OAuth token is not configured");
        }

        let body = serde_json::json!({
            "topicName": self.config.topic,
            "labelIds": self.config.label_filter,
        });

        let resp = self
            .http
            .post(format!("{}/watch", self.api_root))
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "phase": "watch_registration",
                        "status": status.as_u16(),
                        "body": text,
                    })),
                "gmail_push: watch registration failed"
            );
            return Err(anyhow::Error::msg(format!(
                "Gmail watch registration failed ({}): {}",
                status, text
            )));
        }

        let watch: WatchResponse = resp.json().await?;
        let mut history = self.history.lock().await;
        if history.committed == 0 {
            history.committed = watch.history_id;
        }
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!(
                "Gmail watch registered — historyId={}, expiration={}",
                watch.history_id, watch.expiration
            )
        );
        Ok(watch)
    }

    /// Fetch new messages since the given `start_history_id` using the History API.
    pub async fn fetch_history(&self, start_history_id: u64) -> Result<Vec<String>> {
        let mut history = self.history.lock().await;
        let changes = self.read_history_pages(start_history_id).await?;
        // A separate history query must not consume a batch the listener still owes.
        if history.accepted.is_none() {
            history.committed = history.committed.max(changes.terminal);
        }
        Ok(changes.added)
    }

    async fn read_history_pages(&self, start_history_id: u64) -> Result<MailboxChanges> {
        let token = self.config.oauth_token.clone();
        if token.is_empty() {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                "Gmail OAuth token is not configured"
            );
            anyhow::bail!("Gmail OAuth token is not configured");
        }

        let mut changes = MailboxChanges::default();
        let mut page_token: Option<String> = None;

        loop {
            let mut query = self
                .http
                .get(format!("{}/history", self.api_root))
                .bearer_auth(&token)
                .query(&[("startHistoryId", start_history_id)])
                .query(&[
                    ("historyTypes", "messageAdded"),
                    ("historyTypes", "messageDeleted"),
                ]);
            if let Some(token) = &page_token {
                query = query.query(&[("pageToken", token)]);
            }
            let resp = query.send().await?;

            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "phase": "history_fetch",
                            "status": status.as_u16(),
                            "body": text,
                        })),
                    "gmail_push: history fetch failed"
                );
                return Err(anyhow::Error::msg(format!(
                    "Gmail history fetch failed ({}): {}",
                    status, text
                )));
            }

            let history_resp: HistoryPage<DeliveryRecord> = resp.json().await?;

            if let Some(records) = history_resp.history {
                for record in records {
                    changes.added.extend(
                        record
                            .additions
                            .messages_added
                            .into_iter()
                            .map(|added| added.message.id),
                    );
                    changes.deleted.extend(
                        record
                            .deletions
                            .into_iter()
                            .map(|deleted| deleted.message.id),
                    );
                }
            }

            match history_resp.next_page_token {
                Some(token) => page_token = Some(token),
                None => {
                    changes.terminal = history_resp.history_id;
                    return Ok(changes);
                }
            }
        }
    }

    /// Fetch a full message by ID from the Gmail API.
    pub async fn fetch_message(&self, message_id: &str) -> Result<GmailMessage> {
        Ok(self.fetch_delivery_message(message_id).await?.message)
    }

    async fn fetch_delivery_message(&self, message_id: &str) -> Result<DeliveryMessage> {
        let token = self.config.oauth_token.clone();
        let url = format!("{}/messages/{}?format=full", self.api_root, message_id);

        let resp = self.http.get(&url).bearer_auth(&token).send().await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "phase": "message_fetch",
                        "status": status.as_u16(),
                        "body": text,
                    })),
                "gmail_push: message fetch failed"
            );
            return Err(anyhow::Error::msg(format!(
                "Gmail message fetch failed ({}): {}",
                status, text
            )));
        }

        Ok(resp.json().await?)
    }

    pub fn is_sender_allowed(&self, email: &str) -> bool {
        let peers = (self.peer_resolver)();
        Self::is_email_sender_allowed(&peers, email)
    }

    /// Pure, testable predicate that applies the email-allowlist match
    /// semantics against an already-resolved peer list. Shares the in-tree
    /// `crate::allowlist::is_user_allowed_by` matcher with `email_channel`;
    /// domain-class matching is the per-entry comparison.
    fn is_email_sender_allowed(peers: &[String], email: &str) -> bool {
        crate::allowlist::is_user_allowed_by(peers, email, |allowed, email| {
            let email_lower = email.to_lowercase();
            if allowed.starts_with('@') {
                email_lower.ends_with(&allowed.to_lowercase())
            } else if allowed.contains('@') {
                allowed.eq_ignore_ascii_case(email)
            } else {
                email_lower.ends_with(&format!("@{}", allowed.to_lowercase()))
            }
        })
    }

    /// Process a Pub/Sub push notification and dispatch new messages to the agent.
    pub async fn handle_notification(&self, envelope: &PubSubEnvelope) -> Result<()> {
        self.deliver_notification(parse_notification(&envelope.message)?)
            .await
    }

    fn listener_error(reason: &'static str) -> anyhow::Error {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"channel": "gmail_push", "reason": reason})),
            "Gmail push listener could not deliver a notification"
        );
        anyhow::Error::msg(reason)
    }

    /// Attempt delivery using the currently running listener for this channel.
    pub async fn deliver_notification(&self, notification: GmailNotification) -> Result<()> {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!(
                "Gmail push notification: email={}, historyId={}",
                notification.email_address, notification.history_id
            )
        );

        let (done, completion) = tokio::sync::oneshot::channel();
        {
            let listener = self.active_listener.lock().await;
            let inbox = listener
                .as_ref()
                .ok_or_else(|| Self::listener_error("Gmail push listener is unavailable"))?;
            inbox
                .try_send(GmailDeliveryRequest { notification, done })
                .map_err(|error| match error {
                    mpsc::error::TrySendError::Full(_) => {
                        Self::listener_error("Gmail push listener is busy")
                    }
                    mpsc::error::TrySendError::Closed(_) => {
                        Self::listener_error("Gmail push listener stopped")
                    }
                })?;
        }
        completion
            .await
            .map_err(|_| Self::listener_error("Gmail push listener stopped before delivery"))?
    }

    async fn deliver_history(
        &self,
        notification: GmailNotification,
        tx: &mpsc::Sender<ChannelMessage>,
    ) -> Result<()> {
        let mut history = self.history.lock().await;
        if history.committed == 0 {
            history.committed = notification.history_id;
            return Ok(());
        }
        if notification.history_id <= history.committed && history.accepted.is_none() {
            return Ok(());
        }

        let start = history.committed;
        let accepted = history.accepted.get_or_insert_with(HashSet::new);
        let changes = self.read_history_pages(start).await?;
        let terminal = changes.terminal;
        // Gmail can answer before the notification's history is visible. Retain the
        // checkpoint and accepted IDs so Pub/Sub can retry without replaying messages.
        if terminal < notification.history_id || terminal < start {
            anyhow::bail!("Gmail history has not reached the notified cursor");
        }
        for id in changes.added {
            if !changes.deleted.contains(&id) && !accepted.contains(&id) {
                self.deliver_message(&id, tx).await?;
                accepted.insert(id);
            }
        }
        history.committed = terminal;
        history.accepted = None;
        Ok(())
    }

    async fn deliver_message(&self, id: &str, tx: &mpsc::Sender<ChannelMessage>) -> Result<()> {
        // A watch limits notifications, but history can include unrelated additions.
        // Check the labels on the same message snapshot as the body we would send.
        let DeliveryMessage {
            label_ids,
            message: gmail_msg,
        } = self.fetch_delivery_message(id).await?;
        let filter = &self.config.label_filter;
        if !filter.is_empty() && !label_ids.iter().any(|label| filter.contains(label)) {
            return Ok(());
        }

        let sender = extract_header(&gmail_msg, "From").unwrap_or_default();
        let sender_email = extract_email_from_header(&sender);

        if !self.is_sender_allowed(&sender_email) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!("Gmail push: blocked message from {}", sender_email)
            );
            return Ok(());
        }

        let subject = extract_header(&gmail_msg, "Subject").unwrap_or_default();
        let body_text = extract_body_text(&gmail_msg);

        let content = format!("Subject: {subject}\n\n{body_text}");
        let timestamp = gmail_msg
            .internal_date
            .parse::<u64>()
            .map(|ms| ms / 1000)
            .unwrap_or_else(|_| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            });

        let channel_msg = ChannelMessage {
            id: format!("gmail_{}", gmail_msg.id),
            reply_target: sender_email.clone(),
            sender: sender_email,
            content,
            channel: "gmail_push".to_string(),
            channel_alias: Some(self.alias.clone()),
            timestamp,
            thread_ts: Some(gmail_msg.thread_id),
            interruption_scope_id: None,
            attachments: Vec::new(),
            subject: None,

            ..Default::default()
        };
        tx.send(channel_msg)
            .await
            .map_err(|_| Self::listener_error("Gmail push listener closed"))
    }
}

impl ::zeroclaw_api::attribution::Attributable for GmailPushChannel {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Channel(
            ::zeroclaw_api::attribution::ChannelKind::GmailPush,
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[async_trait]
impl Channel for GmailPushChannel {
    async fn start_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        // Gmail push delivery has no typing-indicator concept.
        Ok(())
    }

    async fn stop_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        // Gmail push delivery has no typing-indicator concept.
        Ok(())
    }

    fn name(&self) -> &str {
        "gmail_push"
    }

    async fn send(&self, message: &SendMessage) -> Result<()> {
        // Send via Gmail API (drafts.send or messages.send)
        let token = self.config.oauth_token.clone();
        if token.is_empty() {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                "Gmail OAuth token is not configured for sending"
            );
            anyhow::bail!("Gmail OAuth token is not configured for sending");
        }

        let subject = message.subject.as_deref().unwrap_or("ZeroClaw Message");
        // Sanitize headers to prevent CRLF injection attacks.
        let safe_recipient = sanitize_header_value(&message.recipient);
        let safe_subject = sanitize_header_value(subject);
        let rfc2822 = format!(
            "To: {}\r\nSubject: {}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}",
            safe_recipient, safe_subject, message.content
        );
        let encoded = BASE64.encode(rfc2822.as_bytes());
        // Gmail API uses URL-safe base64 with no padding
        let url_safe = encoded.replace('+', "-").replace('/', "_").replace('=', "");

        let body = serde_json::json!({
            "raw": url_safe,
        });

        let resp = self
            .http
            .post("https://gmail.googleapis.com/gmail/v1/users/me/messages/send")
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "phase": "send",
                        "status": status.as_u16(),
                        "body": text,
                    })),
                "gmail_push: send failed"
            );
            return Err(anyhow::Error::msg(format!(
                "Gmail send failed ({}): {}",
                status, text
            )));
        }

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!("Gmail message sent to {}", message.recipient)
        );
        Ok(())
    }

    async fn listen(&self, tx: mpsc::Sender<ChannelMessage>) -> Result<()> {
        // One active delivery and at most one waiting notification per mailbox.
        // The listener owns accepted work even if its HTTP caller times out.
        let (send, mut inbox) = mpsc::channel::<GmailDeliveryRequest>(1);
        {
            let mut active = self.active_listener.lock().await;
            if active.as_ref().is_some_and(|sender| !sender.is_closed()) {
                anyhow::bail!("Gmail push listener already active");
            }
            *active = Some(send);
        }
        // Preserve the published channel sender for existing readers.
        {
            let mut tx_guard = self.tx.lock().await;
            *tx_guard = Some(tx.clone());
        }

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "Gmail push channel started — registering watch subscription"
        );

        // Register initial watch
        if !self.config.webhook_url.is_empty()
            && let Err(e) = self.register_watch().await
        {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"e": e.to_string()})),
                "Gmail watch registration failed"
            );
            // Non-fatal — external subscription management may be in use
        }

        // Renewal loop: Gmail watch subscriptions expire after 7 days.
        // Re-register every 6 days to maintain continuous coverage.
        let renewal_interval = Duration::from_secs(6 * 24 * 60 * 60); // 6 days
        let mut renewals = tokio::time::interval_at(
            tokio::time::Instant::now() + renewal_interval,
            renewal_interval,
        );
        renewals.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tx.closed() => return Ok(()),
                request = inbox.recv() => {
                    let Some(request) = request else { return Ok(()) };
                    let outcome = tokio::select! {
                        biased;
                        _ = tx.closed() => Err(Self::listener_error("Gmail push receiver closed")),
                        result = self.deliver_history(request.notification, &tx) => result,
                    };
                    let _ = request.done.send(outcome);
                    continue;
                }
                _ = renewals.tick() => {}
            }
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "Gmail push: renewing watch subscription"
            );
            if let Err(e) = self.register_watch().await {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"e": e.to_string()})),
                    "Gmail watch renewal failed"
                );
            }
        }
    }

    async fn health_check(&self) -> bool {
        let token = self.config.oauth_token.clone();
        if token.is_empty() {
            return false;
        }

        match self
            .http
            .get(format!("{}/profile", self.api_root))
            .bearer_auth(&token)
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(resp) => resp.status().is_success(),
            Err(_) => false,
        }
    }
}

// ── Helper functions ─────────────────────────────────────────────

/// Parse and decode the Gmail notification from a Pub/Sub message.
pub fn parse_notification(msg: &PubSubMessage) -> Result<GmailNotification> {
    let decoded = BASE64.decode(&msg.data).map_err(|e| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
            "Invalid base64 in Pub/Sub message"
        );
        anyhow::Error::msg(format!("Invalid base64 in Pub/Sub message: {e}"))
    })?;
    let notification: GmailNotification = serde_json::from_slice(&decoded).map_err(|e| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
            "Invalid JSON in Gmail notification"
        );
        anyhow::Error::msg(format!("Invalid JSON in Gmail notification: {e}"))
    })?;
    Ok(notification)
}

/// Extract a header value from a Gmail message by name.
pub fn extract_header(msg: &GmailMessage, name: &str) -> Option<String> {
    msg.payload.as_ref().and_then(|p| {
        p.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.clone())
    })
}

/// Extract the plain email address from a `From` header value like `"Name <email@example.com>"`.
pub fn extract_email_from_header(from: &str) -> String {
    // The address runs from the first '<' to the last '>' after it; a
    // malformed header with '>' only before '<' falls through to the trim.
    if let Some((_, after_open)) = from.split_once('<')
        && let Some((address, _)) = after_open.rsplit_once('>')
        && !address.is_empty()
    {
        return address.to_string();
    }
    from.trim().to_string()
}

/// Sanitize a string for use in an RFC 2822 header value.
/// Removes CR and LF characters to prevent header injection attacks.
pub fn sanitize_header_value(value: &str) -> String {
    value.chars().filter(|c| *c != '\r' && *c != '\n').collect()
}

/// Extract the plain-text body from a Gmail message.
/// Walks MIME parts looking for `text/plain`; falls back to `text/html`
/// with basic tag stripping; finally falls back to the `snippet`.
pub fn extract_body_text(msg: &GmailMessage) -> String {
    if let Some(ref payload) = msg.payload {
        // Single-part message
        if payload.mime_type == "text/plain"
            && let Some(text) = decode_body(payload.body.as_ref())
        {
            return text;
        }

        // Multipart — walk parts
        if let Some(text) = find_text_in_parts(&payload.parts, "text/plain") {
            return text;
        }
        if let Some(html) = find_text_in_parts(&payload.parts, "text/html") {
            return strip_html(&html);
        }
    }

    // Fallback to snippet
    msg.snippet.clone()
}

/// Recursively search MIME parts for a given content type.
fn find_text_in_parts(parts: &[MessagePart], mime_type: &str) -> Option<String> {
    for part in parts {
        if part.mime_type == mime_type
            && let Some(text) = decode_body(part.body.as_ref())
        {
            return Some(text);
        }
        // Recurse into nested parts
        if let Some(text) = find_text_in_parts(&part.parts, mime_type) {
            return Some(text);
        }
    }
    None
}

/// Decode a base64url-encoded Gmail message body.
fn decode_body(body: Option<&MessageBody>) -> Option<String> {
    body.and_then(|b| {
        b.data.as_ref().and_then(|data| {
            // Gmail API uses URL-safe base64 without padding
            let standard = data.replace('-', "+").replace('_', "/");
            // Restore padding stripped by Gmail API
            let padded = match standard.len() % 4 {
                2 => format!("{standard}=="),
                3 => format!("{standard}="),
                _ => standard,
            };
            BASE64
                .decode(&padded)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
        })
    })
}

/// Basic HTML tag stripper (reuses the pattern from email_channel).
fn strip_html(html: &str) -> String {
    let mut result = String::new();
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => result.push(ch),
            _ => {}
        }
    }
    let mut normalized = String::with_capacity(result.len());
    for word in result.split_whitespace() {
        if !normalized.is_empty() {
            normalized.push(' ');
        }
        normalized.push_str(word);
    }
    normalized
}

// ── Tests ────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn notification(id: u64) -> PubSubEnvelope {
        let payload = serde_json::json!({"emailAddress": "mail@example.invalid", "historyId": id.to_string()});
        PubSubEnvelope {
            message: PubSubMessage {
                data: BASE64.encode(payload.to_string()),
                message_id: format!("event-{id}"),
                publish_time: String::new(),
            },
            subscription: "local".to_owned(),
        }
    }

    fn mock_channel(root: String) -> Arc<GmailPushChannel> {
        let mut channel = GmailPushChannel::new(
            GmailPushConfig {
                enabled: true,
                oauth_token: "unit-test".into(),
                ..Default::default()
            },
            "work",
            Arc::new(|| vec!["alice@example.invalid".into()]),
        );
        channel.api_root = root;
        channel.http = Client::builder().no_proxy().build().unwrap();
        Arc::new(channel)
    }

    async fn start_mock_listener(
        channel: &Arc<GmailPushChannel>,
    ) -> (
        mpsc::Receiver<ChannelMessage>,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        let (tx, rx) = mpsc::channel(8);
        let owner = Arc::clone(channel);
        let handle = zeroclaw_spawn::spawn!(async move { owner.listen(tx).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while channel.tx.lock().await.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("listener installs sender");
        (rx, handle)
    }

    fn history_page(ids: &[&str], terminal: u64) -> serde_json::Value {
        serde_json::json!({
            "historyId":terminal.to_string(), "history":[{"messagesAdded":ids.iter().map(|id| serde_json::json!({"message":{"id":id}})).collect::<Vec<_>>()}]
        })
    }

    fn message(id: &str, from: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "threadId": "thread-1", "labelIds": ["INBOX"],
            "payload": {"headers": [{"name": "From", "value": from}]}
        })
    }

    #[tokio::test]
    async fn gmail_delivery_uses_exact_label_ids_and_allows_an_empty_filter() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

        let server = MockServer::start().await;
        let mut channel = mock_channel(server.uri());
        let channel = Arc::get_mut(&mut channel).unwrap();
        let (tx, mut output) = mpsc::channel(4);
        let mut unlabeled = message("unlabeled", "alice@example.invalid");
        unlabeled.as_object_mut().unwrap().remove("labelIds");
        let mut tagged = message("tagged", "alice@example.invalid");
        tagged["labelIds"] = serde_json::json!(["UNREAD", "Label_42"]);
        for (id, body, reads) in [
            ("unlabeled", unlabeled, 2),
            ("tagged", tagged, 2),
            ("blocked", message("blocked", "other@example.invalid"), 1),
        ] {
            Mock::given(path(format!("/messages/{id}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(reads)
                .mount(&server)
                .await;
        }

        channel.config.label_filter = vec!["INBOX".into(), "label_42".into()];
        channel.deliver_message("unlabeled", &tx).await.unwrap();
        channel.deliver_message("tagged", &tx).await.unwrap();
        assert!(matches!(
            output.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        channel.config.label_filter = vec!["INBOX".into(), "Label_42".into()];
        channel.deliver_message("tagged", &tx).await.unwrap();
        assert_eq!(output.try_recv().unwrap().id, "gmail_tagged");
        channel.config.label_filter.clear();
        channel.deliver_message("unlabeled", &tx).await.unwrap();
        assert_eq!(output.try_recv().unwrap().id, "gmail_unlabeled");
        channel.deliver_message("blocked", &tx).await.unwrap();
        assert!(matches!(
            output.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        server.verify().await;
    }

    #[tokio::test]
    async fn gmail_retry_delivers_remaining_and_new_messages_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::{
            Mock, MockServer, Request, ResponseTemplate,
            matchers::{method, path, query_param},
        };
        let server = MockServer::start().await;
        let channel = mock_channel(server.uri());
        let (mut output, listener) = start_mock_listener(&channel).await;
        channel
            .handle_notification(&notification(10))
            .await
            .unwrap();

        let rounds = AtomicUsize::new(0);
        Mock::given(method("GET"))
            .and(path("/history"))
            .and(query_param("startHistoryId", "10"))
            .respond_with(move |_: &Request| {
                let page = if rounds.fetch_add(1, Ordering::SeqCst) == 0 {
                    history_page(&["m1", "m2"], 20)
                } else {
                    history_page(&["m1", "m2", "filtered", "m3"], 30)
                };
                ResponseTemplate::new(200).set_body_json(page)
            })
            .expect(2)
            .mount(&server)
            .await;
        for (id, from) in [
            ("m1", "alice@example.invalid"),
            ("m3", "alice@example.invalid"),
            ("filtered", "other@example.invalid"),
        ] {
            Mock::given(method("GET"))
                .and(path(format!("/messages/{id}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(message(id, from)))
                .expect(1)
                .mount(&server)
                .await;
        }
        let attempts = AtomicUsize::new(0);
        Mock::given(method("GET"))
            .and(path("/messages/m2"))
            .respond_with(move |_: &Request| {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(503)
                } else {
                    ResponseTemplate::new(200).set_body_json(message("m2", "alice@example.invalid"))
                }
            })
            .expect(2)
            .mount(&server)
            .await;

        assert!(
            channel
                .handle_notification(&notification(20))
                .await
                .is_err()
        );
        assert_eq!(output.try_recv().unwrap().id, "gmail_m1");
        assert!(output.try_recv().is_err());
        channel
            .handle_notification(&notification(30))
            .await
            .unwrap();
        for expected in ["gmail_m2", "gmail_m3"] {
            let delivered = output.try_recv().unwrap();
            assert_eq!(delivered.id, expected);
            assert_eq!(delivered.channel_alias.as_deref(), Some("work"));
        }
        channel
            .handle_notification(&notification(30))
            .await
            .unwrap();
        assert!(output.try_recv().is_err());
        listener.abort();
        assert!(listener.await.unwrap_err().is_cancelled());
        server.verify().await;
    }

    #[tokio::test]
    async fn gmail_stopped_listener_cannot_deliver_into_a_still_open_receiver() {
        let server = wiremock::MockServer::start().await;
        let channel = mock_channel(server.uri());
        let (mut output, listener) = start_mock_listener(&channel).await;
        channel
            .handle_notification(&notification(10))
            .await
            .unwrap();
        listener.abort();
        assert!(listener.await.unwrap_err().is_cancelled());
        assert!(
            channel
                .handle_notification(&notification(11))
                .await
                .is_err()
        );
        assert!(output.try_recv().is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn gmail_inactive_receiver_cannot_consume_the_initial_cursor() {
        let server = wiremock::MockServer::start().await;
        let channel = mock_channel(server.uri());
        assert!(channel.handle_notification(&notification(9)).await.is_err());
        let (output, listener) = start_mock_listener(&channel).await;
        drop(output);
        assert!(
            channel
                .handle_notification(&notification(10))
                .await
                .is_err()
        );
        assert_eq!(channel.history.lock().await.committed, 0);
        assert!(server.received_requests().await.unwrap().is_empty());
        listener.abort();
        let _ = listener.await;
    }

    #[tokio::test]
    async fn gmail_only_confirmed_deletion_releases_a_missing_message_on_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::{
            Mock, MockServer, Request, ResponseTemplate,
            matchers::{method, path, query_param},
        };
        let server = MockServer::start().await;
        let channel = mock_channel(server.uri());
        let (mut output, listener) = start_mock_listener(&channel).await;
        channel
            .handle_notification(&notification(10))
            .await
            .unwrap();
        let reads = AtomicUsize::new(0);
        Mock::given(method("GET")).and(path("/history")).and(query_param("startHistoryId", "10"))
            .respond_with(move |request: &Request| {
                let count = reads.fetch_add(1,Ordering::SeqCst);
                if count >= 3 { return ResponseTemplate::new(400); }
                let retry = count != 0;
                let mut page = history_page(&["gone","next"],20);
                let deletions = request.url.query_pairs().any(|(key,value)| key=="historyTypes" && value=="messageDeleted");
                if retry && deletions {
                    if request.url.query_pairs().any(|(key,value)| key=="pageToken" && value=="A+B/&") {
                        page = serde_json::json!({"historyId":"20","history":[{"messagesDeleted":[{"message":{"id":"gone"}}]}]});
                    } else {
                        page["nextPageToken"] = "A+B/&".into();
                    }
                }
                ResponseTemplate::new(200).set_body_json(page)
            }).expect(3).mount(&server).await;
        Mock::given(method("GET"))
            .and(path("/messages/gone"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/messages/next"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(message("next", "alice@example.invalid")),
            )
            .expect(1)
            .mount(&server)
            .await;
        assert!(
            channel
                .handle_notification(&notification(20))
                .await
                .is_err(),
            "an unexplained 404 must permit retry"
        );
        assert!(output.try_recv().is_err());
        channel
            .handle_notification(&notification(20))
            .await
            .expect("confirmed deletion must release the following message");
        assert_eq!(output.try_recv().unwrap().id, "gmail_next");
        channel
            .handle_notification(&notification(20))
            .await
            .unwrap();
        assert!(output.try_recv().is_err());
        listener.abort();
        let _ = listener.await;
        server.verify().await;
    }

    // ── Notification parsing ─────────────────────────────────────

    #[test]
    fn parse_notification_valid() {
        let payload = serde_json::json!({
            "emailAddress": "user@example.com",
            "historyId": 12345
        });
        let encoded = BASE64.encode(serde_json::to_vec(&payload).unwrap());

        let msg = PubSubMessage {
            data: encoded,
            message_id: "msg-1".into(),
            publish_time: "2026-03-21T08:00:00Z".into(),
        };

        let notification = parse_notification(&msg).unwrap();
        assert_eq!(notification.email_address, "user@example.com");
        assert_eq!(notification.history_id, 12345);
    }

    #[test]
    fn parse_notification_invalid_base64() {
        let msg = PubSubMessage {
            data: "!!!not-base64!!!".into(),
            message_id: "msg-2".into(),
            publish_time: String::new(),
        };
        assert!(parse_notification(&msg).is_err());
    }

    #[test]
    fn parse_notification_invalid_json() {
        let encoded = BASE64.encode(b"not json at all");
        let msg = PubSubMessage {
            data: encoded,
            message_id: "msg-3".into(),
            publish_time: String::new(),
        };
        assert!(parse_notification(&msg).is_err());
    }

    // ── Envelope deserialization ─────────────────────────────────

    #[test]
    fn watch_accepts_gmail_string_history_id() {
        let response: WatchResponse = serde_json::from_str(
            r#"{"historyId":"9007199254740993","expiration":"1700000000000"}"#,
        )
        .unwrap();
        assert_eq!(response.history_id, 9_007_199_254_740_993);
    }

    #[test]
    fn history_page_accepts_gmail_string_history_id() {
        let page: HistoryResponse =
            serde_json::from_str(r#"{"historyId":"18446744073709551615","nextPageToken":"next"}"#)
                .unwrap();
        assert_eq!(page.history_id, u64::MAX);
        assert_eq!(page.next_page_token.as_deref(), Some("next"));
    }

    #[test]
    fn history_ids_preserve_numeric_and_missing_field_behavior() {
        for (json, expected) in [(r#"{"historyId":42}"#, 42), ("{}", 0)] {
            assert_eq!(
                serde_json::from_str::<WatchResponse>(json)
                    .unwrap()
                    .history_id,
                expected
            );
            assert_eq!(
                serde_json::from_str::<HistoryResponse>(json)
                    .unwrap()
                    .history_id,
                expected
            );
        }
        assert!(
            serde_json::from_str::<GmailNotification>(r#"{"emailAddress":"user@example.com"}"#)
                .is_err()
        );
    }

    #[test]
    fn malformed_history_ids_do_not_become_cursors() {
        for id in ["", "+1", "-1", " 1", "1.5", "1e2", "18446744073709551616"] {
            let value = serde_json::json!({"historyId": id});
            assert!(serde_json::from_value::<HistoryResponse>(value).is_err());
        }
        for json in [
            r#"{"historyId":null}"#,
            r#"{"historyId":-1}"#,
            r#"{"historyId":1.5}"#,
        ] {
            assert!(serde_json::from_str::<WatchResponse>(json).is_err());
        }
    }

    #[test]
    fn pubsub_envelope_deserialize() {
        let payload = serde_json::json!({
            "emailAddress": "test@gmail.com",
            "historyId": "999"
        });
        let encoded = BASE64.encode(serde_json::to_vec(&payload).unwrap());

        let json = serde_json::json!({
            "message": {
                "data": encoded,
                "messageId": "pubsub-1",
                "publishTime": "2026-03-21T10:00:00Z"
            },
            "subscription": "projects/my-project/subscriptions/gmail-push"
        });

        let envelope: PubSubEnvelope = serde_json::from_value(json).unwrap();
        assert_eq!(envelope.message.message_id, "pubsub-1");
        assert_eq!(
            envelope.subscription,
            "projects/my-project/subscriptions/gmail-push"
        );

        let notification = parse_notification(&envelope.message).unwrap();
        assert_eq!(notification.email_address, "test@gmail.com");
        assert_eq!(notification.history_id, 999);
    }

    // ── Email extraction from From header ────────────────────────

    #[test]
    fn extract_email_from_header_angle_brackets() {
        assert_eq!(
            extract_email_from_header("John Doe <john@example.com>"),
            "john@example.com"
        );
    }

    #[test]
    fn extract_email_from_header_bare_email() {
        assert_eq!(
            extract_email_from_header("user@example.com"),
            "user@example.com"
        );
    }

    #[test]
    fn extract_email_from_header_empty() {
        assert_eq!(extract_email_from_header(""), "");
    }

    #[test]
    fn extract_email_with_quotes() {
        assert_eq!(
            extract_email_from_header("\"Doe, John\" <john@example.com>"),
            "john@example.com"
        );
    }

    #[test]
    fn extract_email_malformed_angle_brackets() {
        // '>' before '<' with no proper closing — falls back to full trimmed string
        assert_eq!(
            extract_email_from_header("attacker> <victim@example.com"),
            "attacker> <victim@example.com"
        );
        // Properly closed after the second '<'
        assert_eq!(
            extract_email_from_header("attacker> <victim@example.com>"),
            "victim@example.com"
        );
        // No closing '>' at all
        assert_eq!(extract_email_from_header("Name <broken"), "Name <broken");
    }

    #[test]
    fn sanitize_header_strips_crlf() {
        assert_eq!(
            sanitize_header_value("normal@example.com"),
            "normal@example.com"
        );
        assert_eq!(
            sanitize_header_value("evil@example.com\r\nBcc: spy@evil.com"),
            "evil@example.comBcc: spy@evil.com"
        );
        assert_eq!(
            sanitize_header_value("inject\nSubject: fake"),
            "injectSubject: fake"
        );
    }

    // ── Header extraction ────────────────────────────────────────

    #[test]
    fn extract_header_found() {
        let msg = GmailMessage {
            id: "msg-1".into(),
            thread_id: "thread-1".into(),
            snippet: String::new(),
            payload: Some(MessagePayload {
                headers: vec![
                    MessageHeader {
                        name: "From".into(),
                        value: "sender@example.com".into(),
                    },
                    MessageHeader {
                        name: "Subject".into(),
                        value: "Test Subject".into(),
                    },
                ],
                body: None,
                parts: Vec::new(),
                mime_type: String::new(),
            }),
            internal_date: "0".into(),
        };

        assert_eq!(
            extract_header(&msg, "Subject"),
            Some("Test Subject".to_string())
        );
        assert_eq!(
            extract_header(&msg, "from"), // case-insensitive
            Some("sender@example.com".to_string())
        );
        assert_eq!(extract_header(&msg, "X-Missing"), None);
    }

    #[test]
    fn extract_header_no_payload() {
        let msg = GmailMessage {
            id: "msg-2".into(),
            thread_id: String::new(),
            snippet: String::new(),
            payload: None,
            internal_date: "0".into(),
        };
        assert_eq!(extract_header(&msg, "Subject"), None);
    }

    // ── Body text extraction ─────────────────────────────────────

    #[test]
    fn extract_body_text_plain() {
        let plain_b64 = BASE64
            .encode(b"Hello, world!")
            .replace('+', "-")
            .replace('/', "_")
            .replace('=', "");

        let msg = GmailMessage {
            id: "msg-3".into(),
            thread_id: String::new(),
            snippet: "snippet".into(),
            payload: Some(MessagePayload {
                headers: Vec::new(),
                body: Some(MessageBody {
                    data: Some(plain_b64),
                    size: 13,
                }),
                parts: Vec::new(),
                mime_type: "text/plain".into(),
            }),
            internal_date: "0".into(),
        };

        assert_eq!(extract_body_text(&msg), "Hello, world!");
    }

    #[test]
    fn extract_body_text_multipart() {
        let html_b64 = BASE64
            .encode(b"<p>Hello</p>")
            .replace('+', "-")
            .replace('/', "_")
            .replace('=', "");

        let msg = GmailMessage {
            id: "msg-4".into(),
            thread_id: String::new(),
            snippet: "snippet".into(),
            payload: Some(MessagePayload {
                headers: Vec::new(),
                body: None,
                parts: vec![MessagePart {
                    mime_type: "text/html".into(),
                    body: Some(MessageBody {
                        data: Some(html_b64),
                        size: 12,
                    }),
                    parts: Vec::new(),
                    filename: String::new(),
                }],
                mime_type: "multipart/alternative".into(),
            }),
            internal_date: "0".into(),
        };

        assert_eq!(extract_body_text(&msg), "Hello");
    }

    #[test]
    fn extract_body_text_walks_nested_multipart_parts() {
        let plain_b64 = BASE64
            .encode(b"Nested plain text")
            .replace('+', "-")
            .replace('/', "_")
            .replace('=', "");
        let msg = GmailMessage {
            id: "msg-nested".into(),
            thread_id: String::new(),
            snippet: "fallback".into(),
            payload: Some(MessagePayload {
                headers: Vec::new(),
                body: None,
                parts: vec![MessagePart {
                    mime_type: "multipart/alternative".into(),
                    body: None,
                    parts: vec![MessagePart {
                        mime_type: "text/plain".into(),
                        body: Some(MessageBody {
                            data: Some(plain_b64),
                            size: 17,
                        }),
                        parts: Vec::new(),
                        filename: String::new(),
                    }],
                    filename: String::new(),
                }],
                mime_type: "multipart/mixed".into(),
            }),
            internal_date: "0".into(),
        };

        assert_eq!(extract_body_text(&msg), "Nested plain text");
    }

    #[test]
    fn malformed_plain_parts_allow_html_snippet_and_later_valid_plain_fallbacks() {
        let part = |mime_type: &str, data: String| MessagePart {
            mime_type: mime_type.into(),
            body: Some(MessageBody {
                size: data.len() as u64,
                data: Some(data),
            }),
            parts: Vec::new(),
            filename: String::new(),
        };
        // Exercise both malformed base64 and valid base64 containing invalid UTF-8.
        for malformed in ["%%%".to_string(), BASE64.encode([0xff])] {
            let mut msg = GmailMessage {
                id: "fallback-probe".into(),
                thread_id: String::new(),
                snippet: "snippet 回退".into(),
                payload: Some(MessagePayload {
                    headers: Vec::new(),
                    body: None,
                    mime_type: "multipart/alternative".into(),
                    parts: vec![
                        part("text/plain", malformed),
                        part("text/html", BASE64.encode("<p>HTML 回退🦀</p>")),
                    ],
                }),
                internal_date: "0".into(),
            };
            assert_eq!(extract_body_text(&msg), "HTML 回退🦀");

            msg.payload
                .as_mut()
                .unwrap()
                .parts
                .push(part("text/plain", BASE64.encode("plain 中文 e\u{301}")));
            assert_eq!(extract_body_text(&msg), "plain 中文 e\u{301}");

            msg.payload.as_mut().unwrap().parts.truncate(1);
            assert_eq!(extract_body_text(&msg), "snippet 回退");
        }
    }

    #[test]
    fn extract_body_text_fallback_to_snippet() {
        let msg = GmailMessage {
            id: "msg-5".into(),
            thread_id: String::new(),
            snippet: "My snippet text".into(),
            payload: Some(MessagePayload {
                headers: Vec::new(),
                body: None,
                parts: Vec::new(),
                mime_type: "multipart/mixed".into(),
            }),
            internal_date: "0".into(),
        };

        assert_eq!(extract_body_text(&msg), "My snippet text");
    }

    // ── Sender allowlist ─────────────────────────────────────────

    fn empty_resolver() -> Arc<dyn Fn() -> Vec<String> + Send + Sync> {
        Arc::new(Vec::new)
    }

    fn resolver_from(peers: Vec<String>) -> Arc<dyn Fn() -> Vec<String> + Send + Sync> {
        Arc::new(move || peers.clone())
    }

    #[test]
    fn sender_allowed_empty_denies() {
        let ch = GmailPushChannel::new(
            GmailPushConfig::default(),
            "gmail_push_test_alias",
            empty_resolver(),
        );
        assert!(!ch.is_sender_allowed("anyone@example.com"));
    }

    #[test]
    fn sender_allowed_wildcard() {
        let ch = GmailPushChannel::new(
            GmailPushConfig::default(),
            "gmail_push_test_alias",
            resolver_from(vec!["*".into()]),
        );
        assert!(ch.is_sender_allowed("anyone@example.com"));
    }

    #[test]
    fn sender_allowed_specific_email() {
        let ch = GmailPushChannel::new(
            GmailPushConfig::default(),
            "gmail_push_test_alias",
            resolver_from(vec!["user@example.com".into()]),
        );
        assert!(ch.is_sender_allowed("user@example.com"));
        assert!(!ch.is_sender_allowed("other@example.com"));
    }

    #[test]
    fn sender_allowed_domain_with_at() {
        let ch = GmailPushChannel::new(
            GmailPushConfig::default(),
            "gmail_push_test_alias",
            resolver_from(vec!["@example.com".into()]),
        );
        assert!(ch.is_sender_allowed("user@example.com"));
        assert!(ch.is_sender_allowed("admin@example.com"));
        assert!(!ch.is_sender_allowed("user@other.com"));
    }

    #[test]
    fn sender_allowed_domain_without_at() {
        let ch = GmailPushChannel::new(
            GmailPushConfig::default(),
            "gmail_push_test_alias",
            resolver_from(vec!["example.com".into()]),
        );
        assert!(ch.is_sender_allowed("user@example.com"));
        assert!(!ch.is_sender_allowed("user@other.com"));
    }

    // ── Strip HTML ───────────────────────────────────────────────

    #[test]
    fn strip_html_basic() {
        assert_eq!(strip_html("<p>Hello</p>"), "Hello");
    }

    #[test]
    fn strip_html_nested() {
        assert_eq!(
            strip_html("<div><p>Hello <b>World</b></p></div>"),
            "Hello World"
        );
    }

    // ── Config defaults ──────────────────────────────────────────

    #[test]
    fn reload_only_reuses_history_for_the_same_active_mailbox() {
        use zeroclaw_config::schema::{AliasedAgentConfig, Config};

        let mut config = Config::default();
        config.agents.clear();
        let mut agent = AliasedAgentConfig {
            enabled: true,
            ..Default::default()
        };
        agent.channels.push("gmail_push.work".into());
        config.agents.insert("mail".into(), agent);
        config.channels.gmail_push.insert(
            "work".into(),
            GmailPushConfig {
                enabled: true,
                oauth_token: "fixture".into(),
                topic: "original".into(),
                ..Default::default()
            },
        );
        let initial = GmailPushDirectory::default().for_reload(&config);
        let shares_history = |next: &GmailPushDirectory| {
            let original = initial.checkpoints.values().next().unwrap();
            next.checkpoints
                .values()
                .any(|slot| Arc::ptr_eq(slot, original))
        };
        assert!(shares_history(&initial.for_reload(&config)));
        for field in ["oauth", "topic", "labels", "owner", "alias", "disabled"] {
            let mut changed = config.clone();
            let mailbox = changed.channels.gmail_push.get_mut("work").unwrap();
            match field {
                "oauth" => mailbox.oauth_token = "different".into(),
                "topic" => mailbox.topic = "other".into(),
                "labels" => mailbox.label_filter.push("other".into()),
                "owner" => {
                    let agent = changed.agents.remove("mail").unwrap();
                    changed.agents.insert("other".into(), agent);
                }
                "alias" => {
                    let old = changed.channels.gmail_push.remove("work").unwrap();
                    changed.channels.gmail_push.insert("other".into(), old);
                    changed.agents.get_mut("mail").unwrap().channels =
                        vec!["gmail_push.other".into()];
                }
                "disabled" => mailbox.enabled = false,
                _ => unreachable!(),
            }
            let next = initial.for_reload(&changed);
            assert_eq!(next.checkpoints.len(), usize::from(field != "disabled"));
            assert!(!shares_history(&next), "{field}");
            assert!(
                !shares_history(&next.for_reload(&config)),
                "{field} restored"
            );
        }
    }

    #[test]
    fn config_default_values() {
        let config = GmailPushConfig::default();
        assert!(config.topic.is_empty());
        assert_eq!(config.label_filter, vec!["INBOX"]);
        assert!(config.oauth_token.is_empty());
        assert!(config.webhook_url.is_empty());
    }

    #[test]
    fn config_deserialize_with_defaults() {
        let json = r#"{"topic": "projects/my-proj/topics/gmail"}"#;
        let config: GmailPushConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.topic, "projects/my-proj/topics/gmail");
        assert_eq!(config.label_filter, vec!["INBOX"]);
    }

    #[test]
    fn config_serialize_roundtrip() {
        let config = GmailPushConfig {
            enabled: true,
            topic: "projects/test/topics/gmail".into(),
            label_filter: vec!["INBOX".into(), "IMPORTANT".into()],
            oauth_token: "test-token".into(),
            webhook_url: "https://example.com/webhook/gmail".into(),
            webhook_secret: "my-secret".into(),
            excluded_tools: vec![],
        };
        let json = serde_json::to_string(&config).unwrap();
        let deserialized: GmailPushConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.topic, config.topic);
        assert_eq!(deserialized.label_filter, config.label_filter);
        assert_eq!(deserialized.webhook_url, config.webhook_url);
    }

    // ── Channel name ─────────────────────────────────────────────

    #[test]
    fn channel_name() {
        let ch = GmailPushChannel::new(
            GmailPushConfig::default(),
            "gmail_push_test_alias",
            empty_resolver(),
        );
        assert_eq!(ch.name(), "gmail_push");
    }

    // ── Decode body ──────────────────────────────────────────────

    #[test]
    fn decode_body_none() {
        assert!(decode_body(None).is_none());
    }

    #[test]
    fn decode_body_empty_data() {
        let body = MessageBody {
            data: None,
            size: 0,
        };
        assert!(decode_body(Some(&body)).is_none());
    }

    #[test]
    fn decode_body_valid() {
        let b64 = BASE64
            .encode(b"test content")
            .replace('+', "-")
            .replace('/', "_")
            .replace('=', "");
        let body = MessageBody {
            data: Some(b64),
            size: 12,
        };
        assert_eq!(decode_body(Some(&body)), Some("test content".to_string()));
    }
}
