//! The channel trim breadcrumb stays its own front row, and the recorded
//! breadcrumb flag follows that row: a cap eviction keeps the breadcrumb, the
//! next user row is never merged into it, and a flag that no longer matches
//! the front row is lowered instead of pinning a real message.

use super::super::*;
use super::*;
use zeroclaw_infra::session_backend::SessionBackend;

/// Records every request and answers with plain text.
#[derive(Default)]
struct RecordingProvider {
    requests: std::sync::Mutex<Vec<Vec<ChatMessage>>>,
}

#[async_trait::async_trait]
impl ModelProvider for RecordingProvider {
    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        Ok("ok".to_string())
    }

    async fn chat_with_history(
        &self,
        messages: &[ChatMessage],
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(messages.to_vec());
        Ok("Answer: ok".to_string())
    }
}

impl ::zeroclaw_api::attribution::Attributable for RecordingProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "RecordingProvider"
    }
}

fn user_message(id: &str, content: &str) -> zeroclaw_api::channel::ChannelMessage {
    zeroclaw_api::channel::ChannelMessage {
        id: id.to_string(),
        sender: "alice".to_string(),
        reply_target: "chat-breadcrumb".to_string(),
        content: content.to_string(),
        channel: "test-channel".into(),
        channel_alias: None,
        timestamp: 1,
        thread_ts: None,
        interruption_scope_id: None,
        attachments: vec![],
        subject: None,
        ..Default::default()
    }
}

/// Runs one channel turn against a seeded transcript and a context budget
/// that cannot hold the oldest turn; returns the request the model got and
/// the stored transcript afterwards.
async fn run_turn_over_seeded_transcript(
    seed: Vec<ChatMessage>,
    content: &str,
) -> (Vec<ChatMessage>, Vec<ChatMessage>) {
    let tmp = tempfile::TempDir::new().unwrap();
    let backend = Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
    let key = conversation_history_key(&user_message("m0", ""));
    for row in seed {
        backend.append(&key, &row).unwrap();
    }
    backend.set_session_trim_breadcrumb(&key, true).unwrap();

    let channel_impl = Arc::new(RecordingChannel::default());
    let provider = Arc::new(RecordingProvider::default());
    let ctx = test_channel_ctx_with_backend_channel_and_provider(
        Arc::clone(&backend) as Arc<dyn SessionBackend>,
        channel_impl,
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        5000,
    );
    process_channel_message(ctx, user_message("m3", content), CancellationToken::new()).await;

    let sent = provider
        .requests
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("the turn reaches the model");
    (sent, backend.load(&key))
}

/// The recorded flag says a breadcrumb leads the transcript, but the front
/// row is an old real user message (the breadcrumb itself was evicted). The
/// next trim must drop that old message instead of pinning it and dropping
/// the recent turns.
#[test]
fn a_stale_breadcrumb_flag_does_not_pin_an_old_message_over_recent_turns() {
    run_channel_dispatch_test(|| async {
        let old_question = format!("OLD unrelated question. {}", "padding ".repeat(4000));
        let (sent, stored) = run_turn_over_seeded_transcript(
            vec![
                ChatMessage::user(&old_question),
                ChatMessage::assistant("old unrelated answer"),
                ChatMessage::user("RECENT question"),
                ChatMessage::assistant("recent answer"),
            ],
            "follow-up question",
        )
        .await;

        assert!(
            sent.iter().any(|m| m.content.contains("RECENT question")),
            "the recent turn must survive the trim: {sent:?}"
        );
        assert!(
            sent.iter()
                .all(|m| !m.content.contains("OLD unrelated question")),
            "the old message must be trimmed, not pinned as a breadcrumb: {sent:?}"
        );
        assert!(
            stored
                .iter()
                .all(|m| !m.content.contains("OLD unrelated question")),
            "the persisted transcript follows the trim: {stored:?}"
        );
        assert!(
            stored.iter().any(|m| m.content.contains("RECENT question")),
            "the recent turn stays persisted: {stored:?}"
        );
    });
}

/// After a trim the transcript leads with the breadcrumb row. The next turn
/// must not merge the first retained user turn into it, which would pin that
/// turn under the breadcrumb flag.
#[test]
fn the_breadcrumb_row_never_absorbs_the_turn_after_it() {
    run_channel_dispatch_test(|| async {
        let crumb = zeroclaw_runtime::agent::history_trim::breadcrumb();
        let (sent, stored) = run_turn_over_seeded_transcript(
            vec![
                crumb.clone(),
                ChatMessage::user(format!("FIRST kept turn {}", "pad ".repeat(6000))),
                ChatMessage::assistant("first answer"),
                ChatMessage::user("SECOND kept turn"),
                ChatMessage::assistant("second answer"),
            ],
            "third question",
        )
        .await;

        assert!(
            sent.iter().all(|m| !m.content.contains("FIRST kept turn")),
            "the oldest turn after the breadcrumb is the one trimmed: {sent:?}"
        );
        assert!(
            sent.iter().any(|m| m.content.contains("SECOND kept turn")),
            "newer turns survive: {sent:?}"
        );
        assert!(
            sent.iter().any(|m| m.content == crumb.content),
            "the breadcrumb stays its own row: {sent:?}"
        );
        assert_eq!(stored[0].content, crumb.content, "{stored:?}");
        assert!(
            stored
                .iter()
                .all(|m| !m.content.contains("FIRST kept turn")),
            "{stored:?}"
        );
    });
}

#[test]
fn normalization_keeps_the_breadcrumb_row_apart_from_the_next_user_row() {
    let crumb = zeroclaw_runtime::agent::history_trim::breadcrumb();
    let turns = vec![
        crumb.clone(),
        ChatMessage::user("first kept turn"),
        ChatMessage::assistant("answer"),
        ChatMessage::user("one"),
        ChatMessage::user("two"),
    ];
    let normalized = normalize_cached_channel_turns(turns);
    assert_eq!(normalized[0].content, crumb.content);
    assert_eq!(normalized[1].content, "first kept turn");
    assert_eq!(
        normalized.len(),
        4,
        "other consecutive user rows still merge"
    );
    assert_eq!(normalized[3].content, "one\n\ntwo");
}

#[test]
fn cache_cap_eviction_keeps_the_breadcrumb_in_front() {
    let crumb = zeroclaw_runtime::agent::history_trim::breadcrumb();
    let mut turns = vec![crumb.clone()];
    for i in 0..6 {
        turns.push(ChatMessage::user(format!("u{i}")));
        turns.push(ChatMessage::assistant(format!("a{i}")));
    }
    let mut with_flag = turns.clone();
    evict_cached_turns_to_cap(&mut with_flag, 5, true);
    assert_eq!(with_flag.len(), 5);
    assert_eq!(with_flag[0].content, crumb.content);
    assert_eq!(with_flag[4].content, "a5");

    let mut without_flag = turns;
    evict_cached_turns_to_cap(&mut without_flag, 5, false);
    assert_eq!(without_flag.len(), 5);
    assert_eq!(without_flag[4].content, "a5");
    assert_ne!(without_flag[0].content, crumb.content);
}
