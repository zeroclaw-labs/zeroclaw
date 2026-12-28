use anyhow::{Result, bail};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use portable_atomic::{AtomicU64, Ordering};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use zeroclaw_api::channel::{Channel, ChannelMessage, SendMessage};

const DEFAULT_MAX_RETRIES: u32 = 3;
const DEFAULT_RETRY_BASE_DELAY_MS: u64 = 500;
const DEFAULT_RETRY_MAX_DELAY_MS: u64 = 30_000;

/// Generic Webhook channel — receives messages via HTTP POST and sends replies
/// to a configurable outbound URL. This is the "universal adapter" for any system
/// that supports webhooks.
pub struct WebhookChannel {
    alias: String,
    listen_port: u16,
    listen_path: String,
    send_url: Option<String>,
    send_method: String,
    auth_header: Option<String>,
    secret: Option<String>,
    max_retries: u32,
    retry_base_delay_ms: u64,
    retry_max_delay_ms: u64,
}

/// Incoming webhook payload format.
#[derive(Debug, Deserialize)]
struct IncomingWebhook {
    sender: String,
    content: String,
    #[serde(default)]
    thread_id: Option<String>,
}

/// Outgoing webhook payload format.
#[derive(Debug, Serialize)]
struct OutgoingWebhook {
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recipient: Option<String>,
}

impl WebhookChannel {
    pub fn new(
        alias: String,
        listen_port: u16,
        listen_path: Option<String>,
        send_url: Option<String>,
        send_method: Option<String>,
        auth_header: Option<String>,
        secret: Option<String>,
        max_retries: Option<u32>,
        retry_base_delay_ms: Option<u64>,
        retry_max_delay_ms: Option<u64>,
    ) -> Self {
        let path = listen_path.unwrap_or_else(|| "/webhook".to_string());
        // Ensure path starts with /
        let listen_path = if path.starts_with('/') {
            path
        } else {
            format!("/{path}")
        };

        Self {
            alias,
            listen_port,
            listen_path,
            send_url,
            send_method: send_method
                .unwrap_or_else(|| "POST".to_string())
                .to_uppercase(),
            auth_header,
            secret,
            max_retries: max_retries.unwrap_or(DEFAULT_MAX_RETRIES),
            // Clamp delays to >=1ms so a misconfigured `0` does not busy-retry without yielding.
            retry_base_delay_ms: retry_base_delay_ms
                .unwrap_or(DEFAULT_RETRY_BASE_DELAY_MS)
                .max(1),
            retry_max_delay_ms: retry_max_delay_ms
                .unwrap_or(DEFAULT_RETRY_MAX_DELAY_MS)
                .max(1),
        }
    }

    fn http_client(&self) -> reqwest::Client {
        zeroclaw_config::schema::build_runtime_proxy_client("channel.webhook")
    }

    /// Compute the backoff delay for a given attempt, bounded by `retry_max_delay_ms`
    /// and with ±25% jitter applied. Jitter is applied before the final cap, so the
    /// returned delay is strictly `<= retry_max_delay_ms`.
    fn compute_backoff(&self, attempt: u32) -> Duration {
        let multiplier = 1_u64.checked_shl(attempt).unwrap_or(u64::MAX);
        let base = self.retry_base_delay_ms.saturating_mul(multiplier);
        let jittered = apply_jitter(base);
        let capped = jittered.min(self.retry_max_delay_ms);
        Duration::from_millis(capped)
    }

    #[cfg(test)]
    fn verify_signature(&self, body: &[u8], signature: Option<&str>) -> bool {
        let Some(ref secret) = self.secret else {
            return true; // No secret configured, accept all
        };

        let Some(sig) = signature else {
            return false; // Secret is set but no signature header provided
        };

        // HMAC-SHA256 verification
        use hmac::{Hmac, Mac};
        use sha2::Sha256;

        type HmacSha256 = Hmac<Sha256>;

        let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
            return false;
        };
        mac.update(body);

        // Signature should be hex-encoded
        let Ok(expected) = hex::decode(sig.trim_start_matches("sha256=")) else {
            return false;
        };

        mac.verify_slice(&expected).is_ok()
    }

    /// Serve inbound webhook requests on an already-bound listener. Split out
    /// from `listen()` so tests can bind an OS-assigned port and read it back
    /// before the server starts accepting connections.
    pub(crate) async fn listen_with_listener(
        &self,
        listener: tokio::net::TcpListener,
        tx: tokio::sync::mpsc::Sender<ChannelMessage>,
    ) -> Result<()> {
        let state = Arc::new(WebhookState {
            tx,
            secret: self.secret.clone(),
            counter: Arc::new(AtomicU64::new(0)),
            alias: self.alias.clone(),
        });

        let app = build_webhook_router(&self.listen_path, state);

        axum::serve(listener, app).await.map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "Webhook server error"
            );
            anyhow::Error::msg(format!("Webhook server error: {e}"))
        })?;

        Ok(())
    }

    async fn attempt_send(
        &self,
        client: &reqwest::Client,
        send_url: &str,
        payload: &OutgoingWebhook,
    ) -> AttemptOutcome {
        let mut request = match self.send_method.as_str() {
            "PUT" => client.put(send_url),
            _ => client.post(send_url),
        };

        if let Some(ref auth) = self.auth_header {
            request = request.header("Authorization", auth);
        }

        // `send_url` is the operator's own endpoint and is often itself the
        // credential (a hook URL with a secret path or query). A reqwest
        // transport error repeats the URL, and this text is logged on every
        // retry and returned when the retries run out, so the URL is stripped.
        let resp = match request.json(payload).send().await {
            Ok(r) => r,
            Err(e) => {
                return AttemptOutcome::Retry(format!("network error: {}", e.without_url()));
            }
        };

        let status = resp.status();
        if status.is_success() {
            return AttemptOutcome::Success;
        }

        let code = status.as_u16();
        let retry_after = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_retry_after_ms);

        if (code == 429 || code == 503)
            && let Some(ms) = retry_after
        {
            return AttemptOutcome::RetryAfter(Duration::from_millis(ms));
        }

        let body = resp
            .text()
            .await
            .unwrap_or_else(|e| format!("<failed to read response: {e}>"));

        // Retry 429 (rate limit) and 5xx (server errors).
        if code == 429 || (500..600).contains(&code) {
            return AttemptOutcome::Retry(format!("Webhook send failed ({status}): {body}"));
        }

        // Other 4xx → do not retry.
        AttemptOutcome::Fatal(anyhow::Error::msg(format!(
            "Webhook send failed ({status}): {body}"
        )))
    }
}

impl ::zeroclaw_api::attribution::Attributable for WebhookChannel {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Channel(
            ::zeroclaw_api::attribution::ChannelKind::Webhook,
        )
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

/// Apply ±25% jitter to a delay so parallel senders do not thunder-herd.
fn apply_jitter(delay_ms: u64) -> u64 {
    if delay_ms == 0 {
        return 0;
    }
    let jitter_factor = 0.75 + (rand::random::<f64>() * 0.5);
    // Safe: jitter_factor > 0 keeps the product non-negative; f64→u64 cast saturates on overflow.
    ((delay_ms as f64) * jitter_factor) as u64
}

/// Parse a `Retry-After` header value. Supports integer seconds, decimal
/// seconds (truncated to whole seconds), and HTTP-date values.
fn parse_retry_after_ms(value: &str) -> Option<u64> {
    parse_retry_after_ms_at(value, Utc::now())
}

fn parse_retry_after_ms_at(value: &str, now: DateTime<Utc>) -> Option<u64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(seconds) = trimmed.parse::<u64>() {
        return Some(seconds.saturating_mul(1000));
    }
    let whole = trimmed
        .split_once('.')
        .map(|(whole, _)| whole)
        .unwrap_or(trimmed);
    if let Ok(seconds) = whole.parse::<u64>() {
        return Some(seconds.saturating_mul(1000));
    }

    parse_retry_after_http_date(trimmed).map(|date| {
        let delay_ms = date.signed_duration_since(now).num_milliseconds();
        if delay_ms <= 0 {
            0
        } else {
            u64::try_from(delay_ms).unwrap_or(u64::MAX)
        }
    })
}

fn parse_retry_after_http_date(value: &str) -> Option<DateTime<Utc>> {
    if let Ok(date) = NaiveDateTime::parse_from_str(value, "%a, %d %b %Y %H:%M:%S GMT") {
        return Some(DateTime::from_naive_utc_and_offset(date, Utc));
    }
    if let Ok(date) = NaiveDateTime::parse_from_str(value, "%A, %d-%b-%y %H:%M:%S GMT") {
        return Some(DateTime::from_naive_utc_and_offset(date, Utc));
    }
    NaiveDateTime::parse_from_str(value, "%a %b %e %H:%M:%S %Y")
        .ok()
        .map(|date| DateTime::from_naive_utc_and_offset(date, Utc))
}

/// Outcome of a single send attempt.
enum AttemptOutcome {
    Success,
    RetryAfter(Duration),
    Retry(String),
    Fatal(anyhow::Error),
}

// ---------------------------------------------------------------------------
// Webhook state and router (module-level for testability)
// ---------------------------------------------------------------------------

struct WebhookState {
    tx: tokio::sync::mpsc::Sender<ChannelMessage>,
    secret: Option<String>,
    counter: Arc<AtomicU64>,
    alias: String,
}

fn build_webhook_router(listen_path: &str, state: Arc<WebhookState>) -> axum::Router {
    use axum::{Router, routing::post};
    Router::new()
        .route(listen_path, post(handle_webhook))
        .with_state(state)
}

async fn handle_webhook(
    axum::extract::State(state): axum::extract::State<Arc<WebhookState>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::http::StatusCode {
    use axum::http::StatusCode;

    // Verify signature if secret is configured
    if let Some(ref secret) = state.secret {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        type HmacSha256 = Hmac<Sha256>;

        let signature = headers
            .get("x-webhook-signature")
            .and_then(|v| v.to_str().ok());

        let valid = if let Some(sig) = signature {
            if let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) {
                mac.update(&body);
                let expected = hex::decode(sig.trim_start_matches("sha256=")).unwrap_or_default();
                mac.verify_slice(&expected).is_ok()
            } else {
                false
            }
        } else {
            false
        };

        if !valid {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "invalid signature, rejecting request"
            );
            return StatusCode::UNAUTHORIZED;
        }
    }

    let payload: IncomingWebhook = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "invalid JSON payload"
            );
            return StatusCode::BAD_REQUEST;
        }
    };

    if payload.content.is_empty() {
        return StatusCode::BAD_REQUEST;
    }

    let seq = state.counter.fetch_add(1, Ordering::Relaxed);

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let reply_target = payload
        .thread_id
        .clone()
        .unwrap_or_else(|| payload.sender.clone());

    let msg = ChannelMessage {
        id: format!("webhook_{seq}"),
        sender: payload.sender,
        reply_target,
        content: payload.content,
        channel: "webhook".to_string(),
        channel_alias: Some(state.alias.clone()),
        timestamp,
        thread_ts: payload.thread_id,
        interruption_scope_id: None,
        attachments: vec![],
        subject: None,

        ..Default::default()
    };

    if state.tx.send(msg).await.is_err() {
        return StatusCode::SERVICE_UNAVAILABLE;
    }

    StatusCode::OK
}

#[async_trait]
impl Channel for WebhookChannel {
    fn name(&self) -> &str {
        "webhook"
    }

    async fn send(&self, message: &SendMessage) -> Result<()> {
        let Some(ref send_url) = self.send_url else {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "channel: no send_url configured, skipping outbound message"
            );
            return Ok(());
        };

        let client = self.http_client();
        let payload = OutgoingWebhook {
            content: message.content.clone(),
            thread_id: message.thread_ts.clone(),
            recipient: if message.recipient.is_empty() {
                None
            } else {
                Some(message.recipient.clone())
            },
        };

        let total_attempts = self.max_retries.saturating_add(1);

        for attempt in 0..total_attempts {
            let outcome = self.attempt_send(&client, send_url, &payload).await;

            match outcome {
                AttemptOutcome::Success => return Ok(()),
                AttemptOutcome::Fatal(err) => return Err(err),
                AttemptOutcome::RetryAfter(delay) => {
                    if attempt + 1 >= total_attempts {
                        bail!(
                            "Webhook send failed after {total_attempts} attempt(s); last error: rate limited / server error with Retry-After"
                        );
                    }
                    let capped = delay.min(Duration::from_millis(self.retry_max_delay_ms));
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                        &format!(
                            "Webhook send: server requested retry after {}ms (attempt {}/{}), waiting...",
                            capped.as_millis(),
                            attempt + 1,
                            total_attempts
                        )
                    );
                    tokio::time::sleep(capped).await;
                }
                AttemptOutcome::Retry(err_msg) => {
                    if attempt + 1 >= total_attempts {
                        bail!(
                            "Webhook send failed after {total_attempts} attempt(s); last error: {err_msg}"
                        );
                    }
                    let delay = self.compute_backoff(attempt);
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                        &format!(
                            "Webhook send failed (attempt {}/{}): {}; retrying in {}ms",
                            attempt + 1,
                            total_attempts,
                            err_msg,
                            delay.as_millis()
                        )
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }

        anyhow::bail!("webhook send exhausted retries without a terminal result")
    }

    async fn listen(&self, tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> Result<()> {
        // Fail-fast: a webhook with no secret accepts *all* incoming requests,
        // including unauthenticated ones.  Refuse to start so the operator is
        // forced to configure a secret.
        if self.secret.is_none() {
            anyhow::bail!(
                "webhook channel requires a `secret` configured for request \
                 authentication; set [channels.webhook.{}].secret in config \
                 or remove the channel to silence this error",
                self.alias,
            );
        }

        let addr = std::net::SocketAddr::from(([0, 0, 0, 0], self.listen_port));
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!(
                "Webhook channel listening on http://0.0.0.0:{}{} ...",
                self.listen_port, self.listen_path
            )
        );

        let listener = tokio::net::TcpListener::bind(addr).await?;
        self.listen_with_listener(listener, tx).await
    }

    async fn health_check(&self) -> bool {
        // Webhook channel is healthy if the port can be bound (basic check).
        // In practice, once listen() starts the server is running.
        true
    }

    async fn start_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        // No back-channel to a generic webhook client for a typing signal.
        Ok(())
    }

    async fn stop_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_channel() -> WebhookChannel {
        WebhookChannel::new(
            "test-hook".into(),
            8080,
            Some("/webhook".into()),
            Some("https://example.com/callback".into()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
    }

    fn make_channel_with_secret() -> WebhookChannel {
        WebhookChannel::new(
            "test-hook".into(),
            8080,
            None,
            Some("https://example.com/callback".into()),
            None,
            None,
            Some("mysecret".into()),
            None,
            None,
            None,
        )
    }

    fn make_channel_to(url: &str) -> WebhookChannel {
        // Fast retries to keep tests snappy.
        WebhookChannel::new(
            "test-hook".into(),
            8080,
            None,
            Some(url.into()),
            None,
            None,
            None,
            Some(2),
            Some(10),
            Some(100),
        )
    }

    #[test]
    fn default_path() {
        let ch = WebhookChannel::new(
            "test-hook".into(),
            8080,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(ch.listen_path, "/webhook");
    }

    #[test]
    fn path_normalized() {
        let ch = WebhookChannel::new(
            "test-hook".into(),
            8080,
            Some("hooks/incoming".into()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(ch.listen_path, "/hooks/incoming");
    }

    #[test]
    fn send_method_default() {
        let ch = make_channel();
        assert_eq!(ch.send_method, "POST");
    }

    #[test]
    fn send_method_put() {
        let ch = WebhookChannel::new(
            "test-hook".into(),
            8080,
            None,
            Some("https://example.com".into()),
            Some("put".into()),
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(ch.send_method, "PUT");
    }

    #[test]
    fn retry_defaults_applied() {
        let ch = make_channel();
        assert_eq!(ch.max_retries, DEFAULT_MAX_RETRIES);
        assert_eq!(ch.retry_base_delay_ms, DEFAULT_RETRY_BASE_DELAY_MS);
        assert_eq!(ch.retry_max_delay_ms, DEFAULT_RETRY_MAX_DELAY_MS);
    }

    #[test]
    fn retry_overrides_applied() {
        let ch = WebhookChannel::new(
            "test-hook".into(),
            8080,
            None,
            Some("https://example.com".into()),
            None,
            None,
            None,
            Some(0),
            Some(50),
            Some(1_000),
        );
        assert_eq!(ch.max_retries, 0);
        assert_eq!(ch.retry_base_delay_ms, 50);
        assert_eq!(ch.retry_max_delay_ms, 1_000);
    }

    #[test]
    fn backoff_capped_by_max_delay() {
        let ch = WebhookChannel::new(
            "test-hook".into(),
            8080,
            None,
            Some("https://example.com".into()),
            None,
            None,
            None,
            Some(5),
            Some(1_000),
            Some(2_000),
        );
        // Base for attempt=10 is 1_000 * 2^10 = 1_024_000ms. Jitter scales it by
        // [0.75, 1.25] → still well above the 2_000ms cap. The strict cap clamps
        // the jittered value, so the returned delay must equal `retry_max_delay_ms`.
        let d = ch.compute_backoff(10);
        assert_eq!(d.as_millis(), 2_000);
    }

    #[test]
    fn backoff_never_exceeds_max_delay_near_cap() {
        // When the un-capped base is close to `retry_max_delay_ms`, jitter could
        // historically push the result above the cap. With strict capping the
        // returned delay must stay `<= retry_max_delay_ms` on every draw.
        let ch = WebhookChannel::new(
            "test-hook".into(),
            8080,
            None,
            Some("https://example.com".into()),
            None,
            None,
            None,
            Some(5),
            Some(1_000),
            Some(2_000),
        );
        for _ in 0..256 {
            let d = ch.compute_backoff(1); // base = 2_000ms, jitter ∈ [1_500, 2_500]
            assert!(
                d.as_millis() <= 2_000,
                "compute_backoff exceeded retry_max_delay_ms: {}ms",
                d.as_millis()
            );
        }
    }

    #[test]
    fn parse_retry_after_integer_seconds() {
        assert_eq!(parse_retry_after_ms("5"), Some(5_000));
    }

    #[test]
    fn parse_retry_after_decimal_seconds() {
        assert_eq!(parse_retry_after_ms("2.9"), Some(2_000));
    }

    #[test]
    fn parse_retry_after_http_date() {
        let now = DateTime::parse_from_rfc2822("Sun, 06 Nov 1994 08:49:37 GMT")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            parse_retry_after_ms_at("Sun, 06 Nov 1994 08:49:39 GMT", now),
            Some(2_000)
        );
    }

    #[test]
    fn parse_retry_after_obsolete_http_dates() {
        let now = DateTime::parse_from_rfc2822("Sun, 06 Nov 1994 08:49:37 GMT")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            parse_retry_after_ms_at("Sunday, 06-Nov-94 08:49:39 GMT", now),
            Some(2_000)
        );
        assert_eq!(
            parse_retry_after_ms_at("Sun Nov  6 08:49:39 1994", now),
            Some(2_000)
        );
    }

    #[test]
    fn parse_retry_after_past_http_date_as_zero() {
        let now = DateTime::parse_from_rfc2822("Sun, 06 Nov 1994 08:49:39 GMT")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            parse_retry_after_ms_at("Sun, 06 Nov 1994 08:49:37 GMT", now),
            Some(0)
        );
    }

    #[test]
    fn parse_retry_after_rejects_non_numeric() {
        assert_eq!(parse_retry_after_ms("later"), None);
    }

    #[test]
    fn parse_retry_after_empty() {
        assert_eq!(parse_retry_after_ms("  "), None);
    }

    #[test]
    fn parse_retry_after_zero() {
        assert_eq!(parse_retry_after_ms("0"), Some(0));
    }

    #[test]
    fn incoming_payload_deserializes_all_fields() {
        let json = r#"{"sender": "zeroclaw_user", "content": "hello", "thread_id": "t1"}"#;
        let payload: IncomingWebhook = serde_json::from_str(json).unwrap();
        assert_eq!(payload.sender, "zeroclaw_user");
        assert_eq!(payload.content, "hello");
        assert_eq!(payload.thread_id.as_deref(), Some("t1"));
    }

    #[test]
    fn incoming_payload_without_thread() {
        let json = r#"{"sender": "zeroclaw_user", "content": "hi"}"#;
        let payload: IncomingWebhook = serde_json::from_str(json).unwrap();
        assert_eq!(payload.sender, "zeroclaw_user");
        assert_eq!(payload.content, "hi");
        assert!(payload.thread_id.is_none());
    }

    #[test]
    fn outgoing_payload_serializes_content() {
        let payload = OutgoingWebhook {
            content: "response".into(),
            thread_id: Some("t1".into()),
            recipient: Some("zeroclaw_user".into()),
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["content"], "response");
        assert_eq!(json["thread_id"], "t1");
        assert_eq!(json["recipient"], "zeroclaw_user");
    }

    #[test]
    fn outgoing_payload_omits_none_fields() {
        let payload = OutgoingWebhook {
            content: "response".into(),
            thread_id: None,
            recipient: None,
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["content"], "response");
        assert!(json.get("thread_id").is_none());
        assert!(json.get("recipient").is_none());
    }

    #[tokio::test]
    async fn listen_requires_secret() {
        let ch = make_channel(); // no secret
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let err = ch.listen(tx).await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("requires a `secret`"),
            "expected error about missing secret, got: {msg}",
        );
    }

    // ---- Inbound alias routing (gateway handler + downstream lookup) -----

    fn make_channel_with_alias(alias: &str) -> WebhookChannel {
        WebhookChannel::new(
            alias.into(),
            0,
            None,
            None,
            None,
            None,
            Some("mysecret".into()),
            None,
            None,
            None,
        )
    }

    fn sign_body(secret: &str, body: &[u8]) -> String {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        type HmacSha256 = Hmac<Sha256>;
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    /// Spawn a webhook server on an OS-assigned port.
    /// Returns `(port, rx, abort_handle)`; abort the handle to stop the server.
    async fn spawn_webhook(
        ch: WebhookChannel,
    ) -> (
        u16,
        tokio::sync::mpsc::Receiver<ChannelMessage>,
        tokio::task::AbortHandle,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let jh = zeroclaw_spawn::spawn!(async move {
            ch.listen_with_listener(listener, tx).await.ok();
        });
        // Give the server a moment to begin accepting connections.
        tokio::time::sleep(Duration::from_millis(20)).await;
        (port, rx, jh.abort_handle())
    }

    /// POST a signed inbound payload to a spawned webhook listener and return
    /// the HTTP status code.
    async fn post_signed(port: u16, secret: &str, body: &serde_json::Value) -> u16 {
        let bytes = serde_json::to_vec(body).unwrap();
        let sig = sign_body(secret, &bytes);
        reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/webhook"))
            .header("Content-Type", "application/json")
            .header("x-webhook-signature", sig)
            .body(bytes)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    #[tokio::test]
    async fn inbound_message_carries_configured_alias() {
        let ch = make_channel_with_alias("support");
        let (port, mut rx, _jh) = spawn_webhook(ch).await;

        let status = post_signed(
            port,
            "mysecret",
            &serde_json::json!({"sender": "alice", "content": "hello"}),
        )
        .await;
        assert_eq!(status, 200);

        let msg = rx.recv().await.expect("expected a routed message");
        assert_eq!(msg.channel, "webhook");
        assert_eq!(msg.channel_alias.as_deref(), Some("support"));
        assert_eq!(msg.sender, "alice");
        assert_eq!(msg.content, "hello");
    }

    #[tokio::test]
    async fn two_webhook_aliases_route_to_distinct_instances() {
        let alpha = make_channel_with_alias("alpha");
        let beta = make_channel_with_alias("beta");
        let (alpha_port, mut alpha_rx, _alpha_jh) = spawn_webhook(alpha).await;
        let (beta_port, mut beta_rx, _beta_jh) = spawn_webhook(beta).await;

        let alpha_status = post_signed(
            alpha_port,
            "mysecret",
            &serde_json::json!({"sender": "alice", "content": "from alpha"}),
        )
        .await;
        let beta_status = post_signed(
            beta_port,
            "mysecret",
            &serde_json::json!({"sender": "bob", "content": "from beta"}),
        )
        .await;
        assert_eq!(alpha_status, 200);
        assert_eq!(beta_status, 200);

        let alpha_msg = alpha_rx.recv().await.expect("alpha message");
        let beta_msg = beta_rx.recv().await.expect("beta message");

        // Each instance stamps its own configured alias. The bug this guards
        // against had both collapse onto `channel_alias: None` and rely on
        // whichever webhook instance registered the bare `webhook` owner key
        // first, so the two aliases would end up sharing one agent/session.
        assert_eq!(alpha_msg.channel_alias.as_deref(), Some("alpha"));
        assert_eq!(beta_msg.channel_alias.as_deref(), Some("beta"));

        // Downstream session/routing scope keys off `channel_alias` — two
        // aliases must compute distinct keys so they never share a session.
        let alpha_key = crate::orchestrator::conversation_history_key(&alpha_msg);
        let beta_key = crate::orchestrator::conversation_history_key(&beta_msg);
        assert_ne!(alpha_key, beta_key);
        assert!(
            alpha_key.starts_with("webhook_alpha_"),
            "alpha key should be scoped by its own alias: {alpha_key}"
        );
        assert!(
            beta_key.starts_with("webhook_beta_"),
            "beta key should be scoped by its own alias: {beta_key}"
        );
    }

    #[tokio::test]
    async fn single_webhook_config_still_behaves_as_before() {
        // A plain single-instance webhook config: one alias, no siblings.
        // Message parsing, reply-target derivation, and id format must stay
        // exactly as before — the only change is that `channel_alias` is now
        // populated with the configured alias instead of `None`.
        let ch = make_channel_with_alias("primary");
        let (port, mut rx, _jh) = spawn_webhook(ch).await;

        let status = post_signed(
            port,
            "mysecret",
            &serde_json::json!({"sender": "carol", "content": "hi", "thread_id": "t1"}),
        )
        .await;
        assert_eq!(status, 200);

        let msg = rx.recv().await.expect("expected a routed message");
        assert_eq!(msg.channel, "webhook");
        assert_eq!(msg.sender, "carol");
        assert_eq!(msg.content, "hi");
        assert_eq!(msg.reply_target, "t1");
        assert_eq!(msg.thread_ts.as_deref(), Some("t1"));
        assert!(msg.id.starts_with("webhook_"));
        assert_eq!(msg.channel_alias.as_deref(), Some("primary"));
    }

    #[test]
    fn verify_signature_no_secret() {
        let ch = make_channel();
        assert!(ch.verify_signature(b"body", None));
    }

    #[test]
    fn verify_signature_missing_header() {
        let ch = make_channel_with_secret();
        assert!(!ch.verify_signature(b"body", None));
    }

    #[test]
    fn verify_signature_valid() {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        type HmacSha256 = Hmac<Sha256>;

        let ch = make_channel_with_secret();
        let body = b"test body";

        let mut mac = HmacSha256::new_from_slice(b"mysecret").unwrap();
        mac.update(body);
        let sig = hex::encode(mac.finalize().into_bytes());

        assert!(ch.verify_signature(body, Some(&sig)));
    }

    #[test]
    fn verify_signature_invalid() {
        let ch = make_channel_with_secret();
        assert!(!ch.verify_signature(b"body", Some("badhex")));
    }

    fn test_message() -> SendMessage {
        SendMessage::new("hello", "zeroclaw_user")
    }

    /// A hook URL is often the credential itself, and a reqwest transport
    /// error repeats the URL. The server closes every connection, so every
    /// attempt fails the way a refused connection or a timeout does, and the error
    /// returned when the retries run out must not name the URL.
    #[tokio::test]
    async fn send_network_error_does_not_carry_the_send_url() {
        const SECRET: &str = "WEBHOOK-TEST-SECRET-0123456789";
        // A server that closes every connection: the request fails at the
        // transport level on every platform, and the port stays this test's.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        zeroclaw_spawn::spawn!(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        let url = format!("http://{addr}/hooks/{SECRET}?token={SECRET}");

        let ch = make_channel_to(&url);
        let err = ch
            .send(&test_message())
            .await
            .expect_err("the server closes the connection");
        let chain = format!("{err:#}");
        assert!(
            chain.contains("network error"),
            "expected the network error path, got {chain}"
        );
        for rendered in [format!("{err}"), chain, format!("{err:?}")] {
            assert!(
                !rendered.contains(SECRET),
                "network error carries the send URL: {rendered}"
            );
        }
    }

    #[tokio::test]
    async fn send_happy_path_returns_ok() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/cb"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&mock)
            .await;

        let ch = make_channel_to(&format!("{}/cb", mock.uri()));
        ch.send(&test_message()).await.unwrap();
    }

    #[tokio::test]
    async fn send_retries_on_5xx_then_succeeds() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/cb"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .expect(1)
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/cb"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&mock)
            .await;

        let ch = make_channel_to(&format!("{}/cb", mock.uri()));
        ch.send(&test_message()).await.unwrap();
    }

    #[tokio::test]
    async fn send_does_not_retry_on_4xx() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/cb"))
            .respond_with(ResponseTemplate::new(400))
            .expect(1) // exactly one call — must not retry
            .mount(&mock)
            .await;

        let ch = make_channel_to(&format!("{}/cb", mock.uri()));
        let err = ch.send(&test_message()).await.unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn send_retries_on_429_then_exhausts() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/cb"))
            .respond_with(ResponseTemplate::new(429))
            .expect(3) // max_retries=2 → 3 total attempts
            .mount(&mock)
            .await;

        let ch = make_channel_to(&format!("{}/cb", mock.uri()));
        let err = ch.send(&test_message()).await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("3 attempt"),
            "expected attempt count in error: {msg}"
        );
    }

    #[tokio::test]
    async fn send_honors_retry_after_header() {
        use std::time::Instant;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/cb"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/cb"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&mock)
            .await;

        // Use a channel whose retry_max_delay_ms is high enough to let us actually
        // wait the full Retry-After (cap at 2s so we honor the 1s instruction).
        let ch = WebhookChannel::new(
            "test-hook".into(),
            8080,
            None,
            Some(format!("{}/cb", mock.uri())),
            None,
            None,
            None,
            Some(2),
            Some(10),
            Some(2_000),
        );

        let start = Instant::now();
        ch.send(&test_message()).await.unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(900),
            "expected to wait ~1s for Retry-After, elapsed = {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn send_honors_retry_after_http_date_header() {
        use std::time::Instant;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        let retry_at = (Utc::now() + chrono::Duration::seconds(60))
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        Mock::given(method("POST"))
            .and(path("/cb"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", retry_at))
            .up_to_n_times(1)
            .expect(1)
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/cb"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&mock)
            .await;

        let ch = WebhookChannel::new(
            "test-hook".into(),
            8080,
            None,
            Some(format!("{}/cb", mock.uri())),
            None,
            None,
            None,
            Some(2),
            Some(10),
            Some(150),
        );

        let start = Instant::now();
        ch.send(&test_message()).await.unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(100),
            "expected to wait for date-form Retry-After, elapsed = {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn send_honors_retry_after_on_503() {
        use std::time::Instant;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/cb"))
            .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "1"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/cb"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&mock)
            .await;

        let ch = WebhookChannel::new(
            "test-hook".into(),
            8080,
            None,
            Some(format!("{}/cb", mock.uri())),
            None,
            None,
            None,
            Some(2),
            Some(10),
            Some(2_000),
        );

        let start = Instant::now();
        ch.send(&test_message()).await.unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(900),
            "expected to wait ~1s for Retry-After on 503, elapsed = {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn send_max_retries_zero_disables_retry() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/cb"))
            .respond_with(ResponseTemplate::new(503))
            .expect(1) // only one attempt when max_retries=0
            .mount(&mock)
            .await;

        let ch = WebhookChannel::new(
            "test-hook".into(),
            8080,
            None,
            Some(format!("{}/cb", mock.uri())),
            None,
            None,
            None,
            Some(0),
            Some(10),
            Some(100),
        );
        assert!(ch.send(&test_message()).await.is_err());
    }
}
