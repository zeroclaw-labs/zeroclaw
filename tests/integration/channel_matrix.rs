//! Channel routing, outbound messages and trait defaults.

use async_trait::async_trait;
use zeroclaw::channels::{Channel, ChannelMessage, SendMessage};

#[cfg(feature = "channel-telegram")]
#[tokio::test]
async fn messages_routed_to_correct_channel() {
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use zeroclaw::config::{Config, schema::TelegramConfig};

    let server = MockServer::start().await;
    let mut config = Config::default();
    for (alias, token, chat, text) in [
        ("first", "101:fixture", "1001", "first message"),
        ("second", "202:fixture", "2002", "second message"),
    ] {
        config.channels.telegram.insert(
            alias.into(),
            TelegramConfig {
                enabled: true,
                bot_token: token.into(),
                api_base_url: server.uri(),
                ..Default::default()
            },
        );
        Mock::given(method("POST"))
            .and(path(format!("/bot{token}/sendMessage")))
            .and(body_partial_json(json!({"chat_id": chat, "text": text})))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"ok":true,"result":{"message_id":1}})),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    for (channel, chat, text) in [
        ("telegram.second", "2002", "second message"),
        ("telegram.first", "1001", "first message"),
    ] {
        zeroclaw::channels::send_channel_message(&config, channel, chat, text)
            .await
            .unwrap();
    }
    server.verify().await;
}

#[test]
fn send_message_in_thread_none_clears_thread() {
    let reply =
        SendMessage::with_subject("body", "target", "Re: Test").in_thread(Some("thread-1".into()));
    assert_eq!(reply.thread_ts.as_deref(), Some("thread-1"));

    let cleared = reply.in_thread(None);
    assert!(cleared.thread_ts.is_none());
    assert_eq!(cleared.subject.as_deref(), Some("Re: Test"));
    assert_eq!(cleared.recipient, "target");
    assert_eq!(cleared.content, "body");
}

#[test]
fn send_message_empty_subject() {
    let plain = SendMessage::new("body", "target");
    assert!(plain.subject.is_none());
    assert!(plain.thread_ts.is_none());

    let explicit = SendMessage::with_subject("body", "target", "");
    assert_eq!(explicit.subject.as_deref(), Some(""));
}

/// Minimal channel with only the required methods, used to exercise the real
/// `Channel` trait's safe default implementations through dynamic dispatch.
struct MinimalChannel;

impl ::zeroclaw_api::attribution::Attributable for MinimalChannel {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Channel(
            ::zeroclaw_api::attribution::ChannelKind::Webhook,
        )
    }

    fn alias(&self) -> &str {
        "minimal"
    }
}

#[async_trait]
impl Channel for MinimalChannel {
    fn name(&self) -> &str {
        "minimal"
    }

    async fn send(&self, _message: &SendMessage) -> anyhow::Result<()> {
        Ok(())
    }

    async fn listen(&self, _tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn minimal_channel_all_defaults_succeed() {
    let ch: Box<dyn Channel> = Box::new(MinimalChannel);

    assert!(ch.health_check().await);
    assert!(ch.start_typing("user").await.is_ok());
    assert!(ch.stop_typing("user").await.is_ok());
    assert!(!ch.supports_draft_updates());
    assert!(
        ch.send_draft(&SendMessage::new("d", "u"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(ch.update_draft("u", "m", "t").await.is_ok());
    assert!(ch.finalize_draft("u", "m", "t", false).await.is_ok());
    assert!(ch.cancel_draft("u", "m").await.is_ok());
    assert!(ch.add_reaction("c", "m", "\u{1F440}").await.is_ok());
    assert!(ch.remove_reaction("c", "m", "\u{1F440}").await.is_ok());
    assert!(ch.pin_message("c", "m").await.is_ok());
    assert!(ch.unpin_message("c", "m").await.is_ok());
    assert!(
        ch.redact_message("c", "m", Some("test".to_string()))
            .await
            .is_ok()
    );
    assert!(ch.redact_message("c", "m", None).await.is_ok());
}
