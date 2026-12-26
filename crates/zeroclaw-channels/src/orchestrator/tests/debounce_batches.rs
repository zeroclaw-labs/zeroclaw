use super::{
    AgentRouter, SendMessageRecordingChannel, SlowModelProvider, run_message_dispatch_loop,
    test_runtime_ctx_with_config_agent_and_provider_ref,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use zeroclaw_api::channel::ChannelMessage;
use zeroclaw_api::media::{AttachmentKind, AttachmentReference, MediaAttachment};
use zeroclaw_config::schema::{ChannelsConfig, Config};
use zeroclaw_runtime::hooks::{HookHandler, HookResult, HookRunner};

struct CaptureBatch(mpsc::UnboundedSender<ChannelMessage>);

#[async_trait::async_trait]
impl HookHandler for CaptureBatch {
    fn name(&self) -> &str {
        "capture-debounce-batch"
    }

    async fn on_message_received(&self, message: ChannelMessage) -> HookResult<ChannelMessage> {
        self.0.send(message).unwrap();
        HookResult::Cancel("captured before media or provider processing".into())
    }
}

async fn dispatch(channels: ChannelsConfig, messages: Vec<ChannelMessage>) -> Vec<ChannelMessage> {
    let (capture, mut batches) = mpsc::unbounded_channel();
    let mut hooks = HookRunner::new();
    hooks.register(Box::new(CaptureBatch(capture)));
    let ctx = test_runtime_ctx_with_config_agent_and_provider_ref(
        Arc::new(SendMessageRecordingChannel {
            channel_name: "signal",
            ..Default::default()
        }),
        Arc::new(SlowModelProvider {
            delay: Duration::ZERO,
        }),
        Config {
            channels,
            ..Default::default()
        },
        Default::default(),
        "test-provider",
        Some(Arc::new(hooks)),
    );
    let (tx, rx) = mpsc::channel(messages.len());
    for message in messages {
        tx.try_send(message).unwrap();
    }
    drop(tx);
    run_message_dispatch_loop(rx, AgentRouter::single(ctx), 4).await;
    std::iter::from_fn(|| batches.try_recv().ok()).collect()
}

fn signal(id: &str, content: &str) -> ChannelMessage {
    let mut message = ChannelMessage::new(id, "peer", "peer", content, "signal", 1);
    message.channel_alias = Some("inbox".into());
    message
}

fn photo() -> ChannelMessage {
    let mut message = signal("media", "[IMAGE:signal_files/saved.png]");
    message.attachments.push(MediaAttachment {
        file_name: "original.png".into(),
        data: vec![1, 2, 3],
        mime_type: Some("image/png".into()),
        marker: Some(AttachmentReference {
            target: "signal_files/saved.png".into(),
            kind: AttachmentKind::Image,
        }),
    });
    message
}

async fn assert_merged(messages: Vec<ChannelMessage>) {
    let channels = ChannelsConfig {
        debounce_ms: 100,
        ..Default::default()
    };
    let batches = dispatch(channels, messages.clone()).await;
    assert_eq!(batches.len(), 1);
    let batch = &batches[0];
    assert_eq!(batch.id, messages[0].id);
    assert_eq!(batch.voice_origin, messages[0].voice_origin);
    let parts: Vec<_> = messages.iter().map(|msg| msg.content.as_str()).collect();
    assert_eq!(batch.content, parts.join("\n"));
    let expected: Vec<_> = messages.iter().flat_map(|msg| &msg.attachments).collect();
    assert_eq!(batch.attachments.len(), expected.len());
    for (actual, original) in batch.attachments.iter().zip(expected) {
        assert_eq!(actual.data, original.data);
        assert_eq!(actual.file_name, original.file_name);
        assert_eq!(actual.mime_type, original.mime_type);
        assert_eq!(actual.marker, original.marker);
    }
}

#[tokio::test(start_paused = true)]
async fn text_then_media() {
    assert_merged(vec![signal("text", "describe this"), photo()]).await;
}

#[tokio::test(start_paused = true)]
async fn media_then_text() {
    assert_merged(vec![photo(), signal("text", "describe this")]).await;
}

#[tokio::test(start_paused = true)]
async fn repeated_marker_and_unmarked_bytes_keep_member_order() {
    let mut follow_up = photo();
    follow_up.id = "another".into();
    follow_up.voice_origin = true;
    follow_up.attachments[0].data = vec![4, 5];
    follow_up.attachments.push(MediaAttachment {
        file_name: "unsaved.bin".into(),
        data: vec![6],
        ..Default::default()
    });
    assert_merged(vec![photo(), signal("text", "compare"), follow_up]).await;
}

#[tokio::test(start_paused = true)]
async fn default_window_keeps_split_messages_separate() {
    let media = photo();
    let messages = vec![signal("text", "describe this"), media.clone()];
    let mut batches = dispatch(ChannelsConfig::default(), messages).await;
    assert_eq!(batches.len(), 2);
    batches.sort_by_key(|msg| msg.id == "media");
    assert_eq!(batches[0].content, "describe this");
    assert!(batches[0].attachments.is_empty());
    assert_eq!(batches[1].content, media.content);
    assert_eq!(batches[1].attachments.len(), 1);
    let attachment = &batches[1].attachments[0];
    assert_eq!(attachment.data, media.attachments[0].data);
    assert_eq!(attachment.marker, media.attachments[0].marker);
}

#[tokio::test(start_paused = true)]
async fn signal_override_only_batches_the_selected_alias() {
    let channels: ChannelsConfig = toml::from_str(
        r#"
        [debounce_ms_by_alias]
        "signal.inbox" = 100
        "#,
    )
    .unwrap();
    let pair = vec![signal("first", "one"), signal("second", "two")];
    let mut other = pair.clone();
    for message in &mut other {
        message.channel_alias = Some("other".into());
    }
    assert_eq!(dispatch(channels.clone(), other).await.len(), 2);
    let batches = dispatch(channels, pair).await;
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].content, "one\ntwo");
}

#[tokio::test(start_paused = true)]
async fn concurrent_buckets_keep_their_own_media() {
    let mut other = photo();
    other.sender = "second-peer".into();
    other.reply_target = other.sender.clone();
    other.attachments[0].data = vec![9];
    let mut comment = signal("other", "second comment");
    comment.sender.clone_from(&other.sender);
    comment.reply_target.clone_from(&other.reply_target);
    let channels = ChannelsConfig {
        debounce_ms: 100,
        ..Default::default()
    };
    let mut batches = dispatch(
        channels,
        vec![signal("first", "first comment"), comment, other, photo()],
    )
    .await;
    batches.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[0].attachments.len(), 1);
    assert_eq!(batches[0].attachments[0].data, [1, 2, 3]);
    assert_eq!(batches[1].attachments.len(), 1);
    assert_eq!(batches[1].attachments[0].data, [9]);
}

#[tokio::test(start_paused = true)]
async fn singleton_registry_alias_can_supply_a_missing_inbound_alias() {
    let channels = toml::from_str(r#"debounce_ms_by_alias = { "signal.test" = 100 }"#).unwrap();
    let mut messages = vec![signal("first", "describe this"), photo()];
    for message in &mut messages {
        message.channel_alias = None;
    }
    let batches = dispatch(channels, messages).await;
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].channel_alias, None);
    assert_eq!(batches[0].attachments.len(), 1);
}
