use async_trait::async_trait;
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::RwLock;
use uuid::Uuid;
use zeroclaw_api::channel::{Channel, ChannelMessage, SendMessage};

const TWITTER_API_BASE: &str = "https://api.x.com/2";

/// X/Twitter channel — uses the Twitter API v2 with OAuth 2.0 Bearer Token
/// for sending tweets/DMs and filtered stream for receiving mentions.
pub struct TwitterChannel {
    bearer_token: String,
    /// The alias key under `[channels.twitter.<alias>]` this handle is
    /// bound to. Used to scope peer-group writes and resolver lookups.
    alias: String,
    /// Resolves inbound external peers from canonical state at message-time.
    /// No cache (see AGENTS.md "Single Source Of Truth").
    peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    /// Message deduplication set.
    dedup: Arc<RwLock<HashSet<String>>>,
    /// API base URL; tests point it at a mock server.
    api_base: String,
}

/// Deduplication set capacity — evict half of entries when full.
const DEDUP_CAPACITY: usize = 10_000;

impl TwitterChannel {
    pub fn new(
        bearer_token: String,
        alias: impl Into<String>,
        peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) -> Self {
        Self {
            bearer_token,
            alias: alias.into(),
            peer_resolver,
            dedup: Arc::new(RwLock::new(HashSet::new())),
            api_base: TWITTER_API_BASE.to_string(),
        }
    }

    #[cfg(test)]
    fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = api_base.into();
        self
    }

    /// Return the alias under `[channels.twitter.<alias>]` that this
    /// channel handle is bound to.
    pub fn alias(&self) -> &str {
        &self.alias
    }

    fn http_client(&self) -> reqwest::Client {
        zeroclaw_config::schema::build_runtime_proxy_client("channel.twitter")
    }

    /// Single-identifier convenience kept for the unit tests; the polling
    /// path authorizes the whole identity set at once.
    #[cfg(test)]
    fn is_user_allowed(&self, user_id: &str) -> bool {
        self.is_author_allowed(&[user_id])
    }

    /// A tweet carries both a username and a numeric author ID for the same
    /// account, so they are evaluated together against one snapshot of the
    /// peer list. Checking them separately lets a deny on one be defeated by a
    /// wildcard reached through the other.
    fn is_author_allowed(&self, identities: &[&str]) -> bool {
        let peers = (self.peer_resolver)();
        crate::allowlist::is_identity_allowed(
            &peers,
            identities,
            crate::allowlist::Match::Sensitive,
        )
    }

    /// Check and insert tweet ID for deduplication.
    async fn is_duplicate(&self, tweet_id: &str) -> bool {
        if tweet_id.is_empty() {
            return false;
        }

        let mut dedup = self.dedup.write().await;

        if dedup.contains(tweet_id) {
            return true;
        }

        if dedup.len() >= DEDUP_CAPACITY {
            let to_remove: Vec<String> = dedup.iter().take(DEDUP_CAPACITY / 2).cloned().collect();
            for key in to_remove {
                dedup.remove(&key);
            }
        }

        dedup.insert(tweet_id.to_string());
        false
    }

    /// Get the authenticated user's ID for filtered stream rules.
    async fn get_authenticated_user_id(&self) -> anyhow::Result<String> {
        let resp = self
            .http_client()
            .get(format!("{}/users/me", self.api_base))
            .bearer_auth(&self.bearer_token)
            .send()
            .await?;

        let resp = crate::util::ensure_success(resp, "Twitter users/me").await?;

        let data: serde_json::Value = resp.json().await?;
        let user_id = data
            .get("data")
            .and_then(|d| d.get("id"))
            .and_then(|id| id.as_str())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "Missing user id in Twitter response"
                );
                anyhow::Error::msg("Missing user id in Twitter response")
            })?
            .to_string();

        Ok(user_id)
    }

    /// Send a reply tweet.
    async fn create_tweet(
        &self,
        text: &str,
        reply_tweet_id: Option<&str>,
    ) -> anyhow::Result<String> {
        let mut body = json!({ "text": text });

        if let Some(reply_id) = reply_tweet_id {
            body["reply"] = json!({ "in_reply_to_tweet_id": reply_id });
        }

        let resp = self
            .http_client()
            .post(format!("{}/tweets", self.api_base))
            .bearer_auth(&self.bearer_token)
            .json(&body)
            .send()
            .await?;

        let resp = crate::util::ensure_success(resp, "Twitter create tweet").await?;

        let data: serde_json::Value = resp.json().await?;
        let tweet_id = data
            .get("data")
            .and_then(|d| d.get("id"))
            .and_then(|id| id.as_str())
            .unwrap_or("")
            .to_string();

        Ok(tweet_id)
    }

    /// Send a DM to a user.
    async fn send_dm(&self, recipient_id: &str, text: &str) -> anyhow::Result<()> {
        let body = json!({
            "text": text,
        });

        let resp = self
            .http_client()
            .post(format!(
                "{}/dm_conversations/with/{recipient_id}/messages",
                self.api_base
            ))
            .bearer_auth(&self.bearer_token)
            .json(&body)
            .send()
            .await?;

        crate::util::ensure_success(resp, "Twitter DM send").await?;

        Ok(())
    }
}

impl ::zeroclaw_api::attribution::Attributable for TwitterChannel {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Channel(
            ::zeroclaw_api::attribution::ChannelKind::Twitter,
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[async_trait]
impl Channel for TwitterChannel {
    fn name(&self) -> &str {
        "twitter"
    }

    async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
        // recipient format: "dm:{user_id}" for DMs, "tweet:{tweet_id}" for replies
        if let Some(user_id) = message.recipient.strip_prefix("dm:") {
            // Twitter API enforces a 280 char limit on tweets but DMs can be up to 10000.
            self.send_dm(user_id, &message.content).await
        } else if let Some(tweet_id) = message.recipient.strip_prefix("tweet:") {
            // Split long replies into tweet threads (280 char limit).
            let chunks = split_tweet_text(&message.content, 280);
            let mut reply_to = tweet_id.to_string();
            for chunk in chunks {
                reply_to = self.create_tweet(&chunk, Some(&reply_to)).await?;
            }
            Ok(())
        } else {
            // Default: treat as tweet reply
            let chunks = split_tweet_text(&message.content, 280);
            let mut reply_to = message.recipient.clone();
            for chunk in chunks {
                reply_to = self.create_tweet(&chunk, Some(&reply_to)).await?;
            }
            Ok(())
        }
    }

    async fn listen(&self, tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "authenticating..."
        );
        let bot_user_id = self.get_authenticated_user_id().await?;
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"bot_user_id": bot_user_id})),
            "authenticated as user"
        );

        // Poll mentions timeline (filtered stream requires elevated access).
        // Using mentions timeline polling as a more accessible approach.
        let mut since_id: Option<String> = None;
        let poll_interval = std::time::Duration::from_secs(15);
        // Until a mention has been seen, the timeline is bounded by the
        // listener's start, so a restart does not hand the latest mentions,
        // already answered, to the agent again.
        let started_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();

        loop {
            let mut url = format!(
                "{}/users/{bot_user_id}/mentions?tweet.fields=author_id,conversation_id,created_at&expansions=author_id&max_results=20",
                self.api_base
            );

            {
                use std::fmt::Write;
                match since_id {
                    Some(ref id) => {
                        let _ = write!(url, "&since_id={id}");
                    }
                    None => {
                        let _ = write!(url, "&start_time={started_at}");
                    }
                }
            }

            match self
                .http_client()
                .get(&url)
                .bearer_auth(&self.bearer_token)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    let data: serde_json::Value = match resp.json().await {
                        Ok(d) => d,
                        Err(e) => {
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                )
                                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                                "failed to parse mentions response"
                            );
                            tokio::time::sleep(poll_interval).await;
                            continue;
                        }
                    };

                    if let Some(tweets) = data.get("data").and_then(|d| d.as_array()) {
                        // Build user lookup map from includes
                        let user_map: std::collections::HashMap<String, String> = data
                            .get("includes")
                            .and_then(|i| i.get("users"))
                            .and_then(|u| u.as_array())
                            .map(|users| {
                                users
                                    .iter()
                                    .filter_map(|u| {
                                        let id = u.get("id")?.as_str()?.to_string();
                                        let username = u.get("username")?.as_str()?.to_string();
                                        Some((id, username))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();

                        // Process tweets in chronological order (oldest first)
                        for tweet in tweets.iter().rev() {
                            let tweet_id = tweet.get("id").and_then(|i| i.as_str()).unwrap_or("");
                            let author_id = tweet
                                .get("author_id")
                                .and_then(|a| a.as_str())
                                .unwrap_or("");
                            let text = tweet.get("text").and_then(|t| t.as_str()).unwrap_or("");

                            // Skip own tweets
                            if author_id == bot_user_id {
                                continue;
                            }

                            if self.is_duplicate(tweet_id).await {
                                continue;
                            }

                            let username = user_map
                                .get(author_id)
                                .cloned()
                                .unwrap_or_else(|| author_id.to_string());

                            if !self.is_author_allowed(&[&username, author_id]) {
                                ::zeroclaw_log::record!(
                                    DEBUG,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_attrs(::serde_json::json!({"username": username})),
                                    "ignoring mention from unauthorized user"
                                );
                                continue;
                            }

                            let trimmed_text = text.trim();
                            if trimmed_text.is_empty() {
                                continue;
                            }

                            let reply_target = format!("tweet:{tweet_id}");

                            let channel_msg = ChannelMessage {
                                id: Uuid::new_v4().to_string(),
                                sender: username,
                                reply_target,
                                content: trimmed_text.to_string(),
                                channel: "twitter".to_string(),
                                channel_alias: Some(self.alias.clone()),
                                timestamp: std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_secs(),
                                thread_ts: tweet
                                    .get("conversation_id")
                                    .and_then(|c| c.as_str())
                                    .map(|s| s.to_string()),
                                interruption_scope_id: None,
                                attachments: vec![],
                                subject: None,

                                ..Default::default()
                            };

                            if tx.send(channel_msg).await.is_err() {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                                    "message channel closed"
                                );
                                return Ok(());
                            }

                            // Track newest ID for pagination
                            if since_id.as_deref().is_none_or(|s| tweet_id > s) {
                                since_id = Some(tweet_id.to_string());
                            }
                        }
                    }

                    // Update newest_id from meta
                    if let Some(newest) = data
                        .get("meta")
                        .and_then(|m| m.get("newest_id"))
                        .and_then(|n| n.as_str())
                    {
                        since_id = Some(newest.to_string());
                    }
                }
                Ok(resp) => {
                    let status = resp.status();
                    if status.as_u16() == 429 {
                        // Rate limited — back off
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                            "rate limited, backing off 60s"
                        );
                        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                        continue;
                    }
                    let err = resp.text().await.unwrap_or_default();
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(
                                ::serde_json::json!({"error": err, "status": status.to_string()})
                            ),
                        "mentions request failed"
                    );
                }
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                        "mentions request error"
                    );
                }
            }

            tokio::time::sleep(poll_interval).await;
        }
    }

    async fn health_check(&self) -> bool {
        self.get_authenticated_user_id().await.is_ok()
    }

    async fn start_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        // No typing-indicator endpoint in the Twitter/X v2 API.
        Ok(())
    }

    async fn stop_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Split tweet text into tweet-sized chunks, breaking at word boundaries.
fn split_tweet_text(text: &str, max_len: usize) -> Vec<String> {
    if text.len() <= max_len {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut remaining = text;

    while !remaining.is_empty() {
        if remaining.len() <= max_len {
            chunks.push(remaining.to_string());
            break;
        }

        // Find last space within limit.
        let limit = remaining.floor_char_boundary(max_len);
        let window = remaining.get(..limit).unwrap_or(remaining);
        let split_at = window.rfind(' ').unwrap_or(limit);

        // `split_at` is a char boundary: from `floor_char_boundary` or an
        // ASCII space. The fallback keeps the whole rest as the last chunk.
        let (chunk, rest) = remaining
            .split_at_checked(split_at)
            .unwrap_or((remaining, ""));
        chunks.push(chunk.to_string());
        remaining = rest.trim_start();
    }

    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_name() {
        let ch = TwitterChannel::new("token".into(), "twitter_test_alias", Arc::new(Vec::new));
        assert_eq!(ch.name(), "twitter");
    }

    #[test]
    fn test_user_allowed_wildcard() {
        let ch = TwitterChannel::new(
            "token".into(),
            "twitter_test_alias",
            Arc::new(|| vec!["*".into()]),
        );
        assert!(ch.is_user_allowed("anyone"));
    }

    #[test]
    fn twitter_deny_on_the_username_is_not_defeated_by_the_author_id() {
        // A tweet is authorized from both identifiers, so a deny naming one of
        // them must not lose to the wildcard evaluated against the other.
        let ch = TwitterChannel::new(
            "token".into(),
            "twitter_test_alias",
            Arc::new(|| vec!["*".into(), "!spammer".into()]),
        );
        assert!(!ch.is_author_allowed(&["spammer", "1234567890"]));
        assert!(ch.is_author_allowed(&["someone", "999"]));
    }

    /// A tweet with no `author_id` yields `""`, and the username falls back to
    /// that same empty value, so the gate saw a non-empty slice naming nobody
    /// and the wildcard admitted it.
    #[test]
    fn twitter_wildcard_does_not_admit_a_blank_author() {
        let ch = TwitterChannel::new(
            "token".into(),
            "twitter_test_alias",
            Arc::new(|| vec!["*".into()]),
        );
        assert!(!ch.is_author_allowed(&["", ""]));
        assert!(!ch.is_author_allowed(&[" ", ""]));
        // A usable identifier still authorizes, blank sibling or not.
        assert!(ch.is_author_allowed(&["", "1234567890"]));
    }

    #[test]
    fn twitter_deny_on_the_author_id_is_not_defeated_by_the_username() {
        let ch = TwitterChannel::new(
            "token".into(),
            "twitter_test_alias",
            Arc::new(|| vec!["*".into(), "!1234567890".into()]),
        );
        assert!(!ch.is_author_allowed(&["spammer", "1234567890"]));
    }

    #[test]
    fn test_user_allowed_specific() {
        let ch = TwitterChannel::new(
            "token".into(),
            "twitter_test_alias",
            Arc::new(|| vec!["user123".into()]),
        );
        assert!(ch.is_user_allowed("user123"));
        assert!(!ch.is_user_allowed("other"));
    }

    #[test]
    fn test_user_denied_empty() {
        let ch = TwitterChannel::new("token".into(), "twitter_test_alias", Arc::new(Vec::new));
        assert!(!ch.is_user_allowed("anyone"));
    }

    #[tokio::test]
    async fn test_dedup() {
        let ch = TwitterChannel::new("token".into(), "twitter_test_alias", Arc::new(Vec::new));
        assert!(!ch.is_duplicate("tweet1").await);
        assert!(ch.is_duplicate("tweet1").await);
        assert!(!ch.is_duplicate("tweet2").await);
    }

    #[tokio::test]
    async fn test_dedup_empty_id() {
        let ch = TwitterChannel::new("token".into(), "twitter_test_alias", Arc::new(Vec::new));
        assert!(!ch.is_duplicate("").await);
        assert!(!ch.is_duplicate("").await);
    }

    #[tokio::test]
    async fn listen_does_not_replay_mentions_from_before_it_started() {
        use wiremock::matchers::{method, path, query_param_is_missing};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/users/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"id": "42"}})))
            .mount(&server)
            .await;
        // Without a lower bound, the mentions timeline returns the latest
        // mentions, including ones answered before a restart.
        Mock::given(method("GET"))
            .and(path("/users/42/mentions"))
            .and(query_param_is_missing("since_id"))
            .and(query_param_is_missing("start_time"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "100",
                    "author_id": "7",
                    "conversation_id": "100",
                    "created_at": "2020-01-01T00:00:00.000Z",
                    "text": "@bot an old question"
                }],
                "includes": {"users": [{"id": "7", "username": "alice"}]},
                "meta": {"newest_id": "100", "oldest_id": "100", "result_count": 1}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/users/42/mentions"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"meta": {"result_count": 0}})),
            )
            .mount(&server)
            .await;

        let ch = TwitterChannel::new(
            "token".into(),
            "twitter_test_alias",
            Arc::new(|| vec!["*".into()]),
        )
        .with_api_base(server.uri());
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let listener = zeroclaw_spawn::spawn!(async move { ch.listen(tx).await });

        let replayed = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await;
        listener.abort();
        assert!(
            replayed.is_err(),
            "a mention from before the listener started was dispatched: {:?}",
            replayed.ok().flatten().map(|m| m.content)
        );
    }

    #[test]
    fn test_split_tweet_text_short() {
        let chunks = split_tweet_text("hello", 280);
        assert_eq!(chunks, vec!["hello"]);
    }

    #[test]
    fn test_split_tweet_text_long() {
        let text = "a ".repeat(200);
        let chunks = split_tweet_text(text.trim(), 280);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.len() <= 280);
        }
    }

    #[test]
    fn test_split_tweet_text_no_spaces() {
        let text = "a".repeat(300);
        let chunks = split_tweet_text(&text, 280);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 280);
    }

    #[test]
    fn test_split_tweet_text_safe_on_multibyte_boundary() {
        let text = format!("{}{}tail", "a".repeat(279), "😀");
        let chunks = split_tweet_text(&text, 280);

        assert_eq!(chunks.concat(), text);
        assert_eq!(chunks[0], "a".repeat(279));
        assert_eq!(chunks[1], "😀tail");
        for chunk in &chunks {
            assert!(chunk.is_char_boundary(chunk.len()));
        }
    }

    #[test]
    fn test_config_serde() {
        let toml_str = r#"
bearer_token = "AAAA"
"#;
        let config: zeroclaw_config::schema::TwitterConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.bearer_token, "AAAA");
    }

    #[test]
    fn test_config_serde_defaults() {
        let toml_str = r#"
bearer_token = "tok"
"#;
        let config: zeroclaw_config::schema::TwitterConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.bearer_token, "tok");
    }
}
