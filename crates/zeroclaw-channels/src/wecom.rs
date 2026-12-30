use async_trait::async_trait;
use std::sync::Arc;
use zeroclaw_api::channel::{Channel, ChannelMessage, SendMessage};

/// WeCom (WeChat Enterprise) Bot Webhook channel.
/// Sends messages via the WeCom Bot Webhook API. Incoming messages are received
/// through a configurable callback URL that WeCom posts to.
pub struct WeComChannel {
    webhook_key: String,
    /// The alias key under `[channels.wecom.<alias>]` this handle is
    /// bound to. Used to scope peer-group writes and resolver lookups.
    alias: String,
    /// Resolves inbound external peers from canonical state at message-time.
    /// No cache (see AGENTS.md "Single Source Of Truth").
    peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    /// API host, overridable for tests (mirrors `LineChannel`).
    api_base_url: String,
}

impl WeComChannel {
    pub fn new(
        webhook_key: String,
        alias: impl Into<String>,
        peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) -> Self {
        Self {
            webhook_key,
            alias: alias.into(),
            peer_resolver,
            api_base_url: "https://qyapi.weixin.qq.com".into(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_api_base_url(mut self, url: &str) -> Self {
        self.api_base_url = url.trim_end_matches('/').to_string();
        self
    }

    fn http_client(&self) -> reqwest::Client {
        zeroclaw_config::schema::build_runtime_proxy_client("channel.wecom")
    }

    fn webhook_url(&self) -> String {
        format!(
            "{}/cgi-bin/webhook/send?key={}",
            self.api_base_url, self.webhook_key
        )
    }

    /// POST `body` to a Bot Webhook URL.
    ///
    /// The URL carries the webhook key in its query, and a reqwest transport
    /// error (refused connection, DNS failure, timeout) repeats the URL in its
    /// `Display` and `Debug` output. A failed send is logged by the
    /// orchestrator and handed to the model by tools, so the URL is stripped
    /// from the error here. The send request in this file goes through this method.
    async fn post_webhook(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> reqwest::Result<reqwest::Response> {
        self.http_client()
            .post(url)
            .json(body)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
    }

    /// Remove the webhook key from text that came back in a response, in case
    /// whatever answered quoted the request URL.
    fn without_key(&self, text: &str) -> String {
        if self.webhook_key.is_empty() {
            return text.to_string();
        }
        text.replace(&self.webhook_key, "[REDACTED_WEBHOOK_KEY]")
    }

    /// Send `message` to a Bot Webhook URL. A text message may carry at most
    /// 2048 bytes of content, so longer replies go out as several messages.
    async fn send_to(&self, url: &str, message: &SendMessage) -> anyhow::Result<()> {
        for chunk in split_text_chunks(&message.content) {
            self.send_text(url, chunk).await?;
        }
        Ok(())
    }

    async fn send_text(&self, url: &str, content: &str) -> anyhow::Result<()> {
        let body = serde_json::json!({
            "msgtype": "text",
            "text": {
                "content": content,
            }
        });

        let resp = self.post_webhook(url, &body).await?;

        let resp = crate::util::ensure_success(resp, "WeCom webhook send")
            .await
            .map_err(|err| anyhow::Error::msg(self.without_key(&err.to_string())))?;

        // WeCom returns {"errcode":0,"errmsg":"ok"} on success.
        let result: serde_json::Value = resp.json().await?;
        let errcode = result.get("errcode").and_then(|v| v.as_i64()).unwrap_or(-1);
        if errcode != 0 {
            let errmsg = result
                .get("errmsg")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown error");
            anyhow::bail!(
                "WeCom API error (errcode={errcode}): {}",
                self.without_key(errmsg)
            );
        }

        Ok(())
    }

    pub fn is_user_allowed(&self, user_id: &str) -> bool {
        let peers = (self.peer_resolver)();
        let allowed =
            crate::allowlist::is_user_allowed(&peers, user_id, crate::allowlist::Match::Sensitive);
        ::zeroclaw_log::record!(TRACE, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(::serde_json::json!({"channel": "wecom", "alias": self.alias, "user_id": user_id, "allowed": allowed})), "wecom allowlist decision");
        allowed
    }
}

impl ::zeroclaw_api::attribution::Attributable for WeComChannel {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Channel(::zeroclaw_api::attribution::ChannelKind::WeCom)
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[async_trait]
impl Channel for WeComChannel {
    async fn start_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        // No typing-indicator endpoint in the WeCom API.
        Ok(())
    }

    async fn stop_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        // No typing-indicator endpoint in the WeCom API.
        Ok(())
    }

    fn name(&self) -> &str {
        "wecom"
    }

    async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
        self.send_to(&self.webhook_url(), message).await
    }

    async fn listen(&self, tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "channel ready (send-only via Bot Webhook)"
        );
        tx.closed().await;
        Ok(())
    }

    async fn health_check(&self) -> bool {
        // WeCom's Bot Webhook API has no side-effect-free validation surface:
        // every documented webhook operation posts a visible message to the
        // group. Routine health and doctor checks must not create user-visible
        // traffic, so this validates configuration only. Delivery — including
        // WeCom's application-level `errcode` — is validated on real sends.
        let configured = !self.webhook_key.trim().is_empty();
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"alias": self.alias, "configured": configured})),
            "wecom health: configuration-only validation (the webhook API has no message-free probe)"
        );
        configured
    }
}

/// Maximum content length of a Bot Webhook text message, in bytes.
const WECOM_TEXT_MAX_BYTES: usize = 2048;

/// Split `content` into pieces of at most `WECOM_TEXT_MAX_BYTES` bytes,
/// preferring to break after a newline and never inside a character.
fn split_text_chunks(content: &str) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut rest = content;
    while rest.len() > WECOM_TEXT_MAX_BYTES {
        let limit = rest.floor_char_boundary(WECOM_TEXT_MAX_BYTES);
        let window = rest.get(..limit).unwrap_or(rest);
        let cut = match window.rfind('\n') {
            Some(i) if i > 0 => i + 1,
            _ => limit,
        };
        let Some((head, tail)) = rest.split_at_checked(cut) else {
            break;
        };
        chunks.push(head);
        rest = tail;
    }
    chunks.push(rest);
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_name() {
        let ch = WeComChannel::new("test-key".into(), "wecom_test_alias", Arc::new(Vec::new));
        assert_eq!(ch.name(), "wecom");
    }

    /// The webhook URL carries the key and a reqwest transport error repeats
    /// the URL. The server closes the connection, so the request fails the
    /// way a refused connection or a timeout against the real API does.
    #[tokio::test]
    async fn transport_error_does_not_carry_the_webhook_key() {
        const KEY: &str = "WECOM-TEST-KEY-0123456789";
        // A server that closes every connection: the request fails at the
        // transport level on every platform, and the port stays this test's.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        zeroclaw_spawn::spawn!(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        let url = format!("http://{addr}/cgi-bin/webhook/send?key={KEY}");
        let ch = WeComChannel::new(KEY.into(), "wecom_test_alias", Arc::new(Vec::new));

        let err = ch
            .post_webhook(&url, &serde_json::json!({"msgtype": "text"}))
            .await
            .expect_err("the server closes the connection");
        let err = anyhow::Error::from(err);
        let chain = format!("{err:#}");
        assert!(
            chain.contains("error sending request"),
            "expected a transport error, got {chain}"
        );
        for rendered in [format!("{err}"), chain, format!("{err:?}")] {
            assert!(
                !rendered.contains(KEY),
                "transport error carries the webhook key: {rendered}"
            );
        }
    }

    /// The remaining webhook request goes through `post_webhook`; a second
    /// `.send()` in production code would be a request whose error can carry
    /// the key. Health checks no longer post.
    #[test]
    fn every_webhook_request_goes_through_post_webhook() {
        const SRC: &str = include_str!("wecom.rs");
        let boundary = SRC
            .find("\n#[cfg(test)]")
            .expect("#[cfg(test)] boundary not found");
        let production: String = SRC[..boundary]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert_eq!(production.matches(".send()").count(), 1);
        assert_eq!(production.matches(".post_webhook(").count(), 1);
    }

    #[test]
    fn without_key_removes_the_key_from_response_text() {
        let ch = WeComChannel::new("abc-123".into(), "wecom_test_alias", Arc::new(Vec::new));
        assert_eq!(
            ch.without_key("no route for /cgi-bin/webhook/send?key=abc-123"),
            "no route for /cgi-bin/webhook/send?key=[REDACTED_WEBHOOK_KEY]"
        );
        assert_eq!(ch.without_key("invalid webhook url"), "invalid webhook url");
        let empty = WeComChannel::new(String::new(), "wecom_test_alias", Arc::new(Vec::new));
        assert_eq!(empty.without_key("abc"), "abc");
    }

    #[tokio::test]
    async fn long_text_is_sent_in_chunks_within_the_webhook_limit() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"errcode": 0, "errmsg": "ok"})),
            )
            .mount(&server)
            .await;

        // 800 CJK characters are 2401 bytes: over the 2048-byte text limit
        // even though the character count is well under it.
        let first = "企业微信".repeat(150);
        let second = "机器人消息".repeat(40);
        let content = format!("{first}\n{second}");
        assert!(content.len() > WECOM_TEXT_MAX_BYTES);

        let ch = WeComChannel::new("k".into(), "wecom_test_alias", Arc::new(Vec::new));
        ch.send_to(&server.uri(), &SendMessage::new(content.clone(), "group"))
            .await
            .expect("send succeeds");

        let requests = server.received_requests().await.expect("requests");
        let sent: Vec<String> = requests
            .iter()
            .map(|r| {
                let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                body["text"]["content"].as_str().unwrap().to_string()
            })
            .collect();
        assert_eq!(sent.len(), 2, "expected two chunks, got {sent:?}");
        for chunk in &sent {
            assert!(
                chunk.len() <= WECOM_TEXT_MAX_BYTES,
                "chunk is {} bytes",
                chunk.len()
            );
        }
        assert_eq!(sent[0], format!("{first}\n"));
        assert_eq!(sent.concat(), content);
    }

    #[test]
    fn split_text_chunks_keeps_short_text_and_char_boundaries() {
        assert_eq!(split_text_chunks("hello"), vec!["hello"]);
        assert_eq!(split_text_chunks(""), vec![""]);
        let long = "é".repeat(WECOM_TEXT_MAX_BYTES);
        let chunks = split_text_chunks(&long);
        assert_eq!(chunks.len(), 2);
        assert!(chunks.iter().all(|c| c.len() <= WECOM_TEXT_MAX_BYTES));
        assert_eq!(chunks.concat(), long);
    }

    #[test]
    fn split_text_chunks_handles_multibyte_text_without_newlines() {
        let long = "界".repeat(1500);
        let chunks = split_text_chunks(&long);
        // 4500 bytes; 2048 falls inside a character, so each cut rounds down.
        assert_eq!(chunks.len(), 3);
        for chunk in &chunks {
            assert!(chunk.len() <= WECOM_TEXT_MAX_BYTES);
            assert!(std::str::from_utf8(chunk.as_bytes()).is_ok());
        }
        assert_eq!(chunks.concat(), long);
    }

    #[test]
    fn test_webhook_url() {
        let ch = WeComChannel::new("abc-123".into(), "wecom_test_alias", Arc::new(Vec::new));
        assert_eq!(
            ch.webhook_url(),
            "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=abc-123"
        );
    }

    #[test]
    fn test_user_allowed_wildcard() {
        let ch = WeComChannel::new(
            "key".into(),
            "wecom_test_alias",
            Arc::new(|| vec!["*".into()]),
        );
        assert!(ch.is_user_allowed("anyone"));
    }

    #[test]
    fn test_user_allowed_specific() {
        let ch = WeComChannel::new(
            "key".into(),
            "wecom_test_alias",
            Arc::new(|| vec!["user123".into()]),
        );
        assert!(ch.is_user_allowed("user123"));
        assert!(!ch.is_user_allowed("other"));
    }

    #[test]
    fn test_user_denied_empty() {
        let ch = WeComChannel::new("key".into(), "wecom_test_alias", Arc::new(Vec::new));
        assert!(!ch.is_user_allowed("anyone"));
    }

    #[tokio::test]
    async fn health_check_is_side_effect_free_and_reflects_configuration() {
        use wiremock::MockServer;

        // No mock is mounted: any request would fail the test via the
        // received-requests assertion below.
        let server = MockServer::start().await;

        let ch = WeComChannel::new("key-abc".into(), "wecom_test_alias", Arc::new(Vec::new))
            .with_api_base_url(&server.uri());
        assert!(ch.health_check().await, "configured key reads healthy");

        let empty = WeComChannel::new(String::new(), "wecom_test_alias", Arc::new(Vec::new))
            .with_api_base_url(&server.uri());
        assert!(!empty.health_check().await, "missing key reads unhealthy");

        let received = server.received_requests().await.unwrap_or_default();
        assert!(
            received.is_empty(),
            "health_check must not call the WeCom API (would post a visible message); saw {} request(s)",
            received.len()
        );
    }

    #[tokio::test]
    async fn send_reports_api_level_failure_despite_http_success() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/cgi-bin/webhook/send"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "errcode": 93000,
                "errmsg": "invalid webhook url"
            })))
            .mount(&server)
            .await;

        let ch = WeComChannel::new("bad-key".into(), "wecom_test_alias", Arc::new(Vec::new))
            .with_api_base_url(&server.uri());

        let error = ch
            .send(&SendMessage::new("hello", "group"))
            .await
            .expect_err("HTTP 200 with nonzero errcode must not read as delivered");
        let message = error.to_string();
        assert!(
            message.contains("errcode=93000"),
            "error should surface the WeCom errcode: {message}"
        );
    }

    #[tokio::test]
    async fn send_succeeds_on_errcode_zero() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/cgi-bin/webhook/send"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "errcode": 0,
                "errmsg": "ok"
            })))
            .mount(&server)
            .await;

        let ch = WeComChannel::new("good-key".into(), "wecom_test_alias", Arc::new(Vec::new))
            .with_api_base_url(&server.uri());

        ch.send(&SendMessage::new("hello", "group"))
            .await
            .expect("errcode 0 delivers");
    }

    #[test]
    fn v2_allowed_users_fold_into_peer_groups() {
        // V2 `[channels.wecom].allowed_users` migrates into a synthesized
        // `[peer_groups.wecom_default]` block in V3. The wildcard sentinel is
        // filtered out during synthesis so only concrete usernames survive as
        // external peers.
        let v2_toml = r#"
schema_version = 2

[channels.wecom]
enabled = true
webhook_key = "key-abc-123"
allowed_users = ["user1", "*"]
"#;
        let cfg = zeroclaw_config::migration::migrate_to_current(v2_toml)
            .expect("V2 wecom config migrates to V3");
        let wecom = cfg
            .channels
            .wecom
            .get("default")
            .expect("V2 wecom folds under alias `default`");
        assert_eq!(wecom.webhook_key, "key-abc-123");

        let group = cfg
            .peer_groups
            .get("wecom_default")
            .expect("wecom allow-list synthesizes [peer_groups.wecom_default]");
        assert_eq!(group.channel, "wecom");
        let peers: Vec<&str> = group.external_peers.iter().map(|p| p.as_str()).collect();
        assert_eq!(peers, vec!["user1"]);
    }

    #[test]
    fn v2_no_allowed_users_synthesizes_no_peer_group() {
        // V2 wecom without `allowed_users` must not synthesize a peer group.
        let v2_toml = r#"
schema_version = 2

[channels.wecom]
enabled = true
webhook_key = "key"
"#;
        let cfg = zeroclaw_config::migration::migrate_to_current(v2_toml)
            .expect("V2 wecom config without allowed_users migrates");
        assert!(
            !cfg.peer_groups.contains_key("wecom_default"),
            "no peer group synthesized when allowed_users is absent"
        );
    }
}
