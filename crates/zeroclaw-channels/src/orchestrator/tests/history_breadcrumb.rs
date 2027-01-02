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

/// Runs `interfere` with a second handle right after the real backend's first
/// read, the way a session tool in another component writes while channel
/// startup is restoring the session.
struct WritesAfterFirstRead {
    inner: std::sync::Arc<dyn SessionBackend>,
    writer: std::sync::Arc<dyn SessionBackend>,
    interfere: fn(&dyn SessionBackend, &str),
}

impl SessionBackend for WritesAfterFirstRead {
    fn load(&self, key: &str) -> Vec<ChatMessage> {
        self.inner.load(key)
    }
    fn append(&self, key: &str, message: &ChatMessage) -> std::io::Result<()> {
        self.inner.append(key, message)
    }
    fn remove_last(&self, key: &str) -> std::io::Result<bool> {
        self.inner.remove_last(key)
    }
    fn list_sessions(&self) -> Vec<String> {
        self.inner.list_sessions()
    }
    fn reconcile_conversation_state(
        &self,
        key: &str,
        decide: &mut zeroclaw_infra::session_backend::ConversationDecision<'_>,
    ) -> std::io::Result<()> {
        let mut first = true;
        self.inner
            .reconcile_conversation_state(key, &mut |messages, flag| {
                if std::mem::take(&mut first) {
                    (self.interfere)(self.writer.as_ref(), key);
                }
                decide(messages, flag)
            })
    }
}

/// One row count over the cap that ends in an assistant row, one over it that
/// ends in an unanswered user row, and one unanswered row under the cap.
const CONCURRENT_APPEND_ROWS: [usize; 3] = [MAX_CHANNEL_HISTORY + 2, MAX_CHANNEL_HISTORY + 1, 3];

fn seed_rows(backend: &dyn SessionBackend, key: &str, rows: usize) {
    for i in 0..rows {
        let message = if i % 2 == 0 {
            ChatMessage::user(format!("turn {i}"))
        } else {
            ChatMessage::assistant(format!("reply {i}"))
        };
        backend.append(key, &message).unwrap();
    }
}

fn role_and_content(messages: &[ChatMessage]) -> Vec<(&str, &str)> {
    messages
        .iter()
        .map(|m| (m.role.as_str(), m.content.as_str()))
        .collect()
}

fn assert_hydration_keeps_a_concurrent_append(
    open: &dyn Fn() -> std::sync::Arc<dyn SessionBackend>,
    rows: usize,
) {
    let key = "concurrent";
    let inner = open();
    seed_rows(inner.as_ref(), key, rows);
    let backend = WritesAfterFirstRead {
        inner: inner.clone(),
        writer: open(),
        interfere: |writer, key| {
            writer
                .append(key, &ChatMessage::user("appended meanwhile"))
                .unwrap();
        },
    };

    let hydrated = hydrate_session_transcript(&backend, key)
        .expect("reconciliation must succeed")
        .expect("session must hydrate");

    let stored = inner.load(key);
    assert!(
        stored.iter().any(|m| m.content == "appended meanwhile"),
        "the appended message was overwritten: {:?}",
        role_and_content(&stored)
    );
    assert_eq!(
        role_and_content(&hydrated.messages),
        role_and_content(&stored),
        "the restored conversation must match storage"
    );
}

fn assert_hydration_restores_nothing_once_deleted(
    open: &dyn Fn() -> std::sync::Arc<dyn SessionBackend>,
) {
    let key = "deleted";
    let inner = open();
    seed_rows(inner.as_ref(), key, MAX_CHANNEL_HISTORY + 2);
    let backend = WritesAfterFirstRead {
        inner: inner.clone(),
        writer: open(),
        interfere: |writer, key| {
            writer.delete_session(key).unwrap();
        },
    };

    let hydrated = hydrate_session_transcript(&backend, key).expect("nothing failed");

    assert!(hydrated.is_none(), "a deleted session must not be restored");
    assert!(inner.load(key).is_empty());
}

#[test]
fn hydration_and_concurrent_writers_jsonl() {
    let fresh = || tempfile::TempDir::new().unwrap();
    let open_in = |dir: &std::path::Path| -> std::sync::Arc<dyn SessionBackend> {
        std::sync::Arc::new(zeroclaw_infra::session_store::SessionStore::new(dir).unwrap())
    };
    for rows in CONCURRENT_APPEND_ROWS {
        let tmp = fresh();
        assert_hydration_keeps_a_concurrent_append(&|| open_in(tmp.path()), rows);
    }
    let tmp = fresh();
    assert_hydration_restores_nothing_once_deleted(&|| open_in(tmp.path()));
}

#[test]
fn hydration_and_concurrent_writers_sqlite() {
    let fresh = || tempfile::TempDir::new().unwrap();
    let open_in = |dir: &std::path::Path| -> std::sync::Arc<dyn SessionBackend> {
        std::sync::Arc::new(zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(dir).unwrap())
    };
    for rows in CONCURRENT_APPEND_ROWS {
        let tmp = fresh();
        assert_hydration_keeps_a_concurrent_append(&|| open_in(tmp.path()), rows);
    }
    let tmp = fresh();
    assert_hydration_restores_nothing_once_deleted(&|| open_in(tmp.path()));
}

/// Appends one row to the store while the model is answering, the way
/// `sessions_send` does, on the first request only.
struct SendsDuringTheCall {
    inner: RecordingProvider,
    backend: Arc<SqliteSessionBackend>,
    key: String,
    pending: std::sync::Mutex<Option<&'static str>>,
}

#[async_trait::async_trait]
impl ModelProvider for SendsDuringTheCall {
    async fn chat_with_system(
        &self,
        system_prompt: Option<&str>,
        message: &str,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        self.inner
            .chat_with_system(system_prompt, message, model, temperature)
            .await
    }

    async fn chat_with_history(
        &self,
        messages: &[ChatMessage],
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        if let Some(sent) = self.pending.lock().unwrap().take() {
            self.backend
                .append(&self.key, &ChatMessage::user(sent))
                .unwrap();
        }
        self.inner
            .chat_with_history(messages, model, temperature)
            .await
    }
}

impl ::zeroclaw_api::attribution::Attributable for SendsDuringTheCall {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        self.inner.role()
    }
    fn alias(&self) -> &str {
        "SendsDuringTheCall"
    }
}

/// A turn that trims rewrites the transcript from the cache; a row sent while
/// the model was answering is not in the cache and must survive, and the next
/// turn must see it.
#[test]
fn a_row_sent_during_a_trimming_turn_is_kept_and_seen_next_turn() {
    run_channel_dispatch_test(|| async {
        let tmp = tempfile::TempDir::new().unwrap();
        let backend = Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        let key = conversation_history_key(&user_message("m0", ""));
        for row in [
            ChatMessage::user(format!("OLD question. {}", "padding ".repeat(4000))),
            ChatMessage::assistant("old answer"),
            ChatMessage::user("RECENT question"),
            ChatMessage::assistant("recent answer"),
        ] {
            backend.append(&key, &row).unwrap();
        }
        let provider = Arc::new(SendsDuringTheCall {
            inner: RecordingProvider::default(),
            backend: Arc::clone(&backend),
            key: key.clone(),
            pending: std::sync::Mutex::new(Some("SENT during the turn")),
        });
        let ctx = test_channel_ctx_with_backend_channel_and_provider(
            Arc::clone(&backend) as Arc<dyn SessionBackend>,
            Arc::new(RecordingChannel::default()),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            5000,
        );

        process_channel_message(
            Arc::clone(&ctx),
            user_message("m1", "first follow-up"),
            CancellationToken::new(),
        )
        .await;
        let after_first = backend.load(&key);
        process_channel_message(
            ctx,
            user_message("m2", "second follow-up"),
            CancellationToken::new(),
        )
        .await;

        let count = |rows: &[ChatMessage], needle: &str| {
            rows.iter()
                .filter(|row| row.content.contains(needle))
                .count()
        };
        assert_eq!(count(&after_first, "OLD question"), 0, "{after_first:?}");
        assert_eq!(count(&after_first, "SENT during"), 1, "{after_first:?}");
        assert_eq!(count(&after_first, "Answer: ok"), 1, "{after_first:?}");
        let second_request = provider
            .inner
            .requests
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("the second turn reaches the model");
        assert_eq!(
            count(&second_request, "SENT during"),
            1,
            "{second_request:?}"
        );
        let stored = backend.load(&key);
        assert_eq!(count(&stored, "SENT during"), 1, "{stored:?}");
        assert_eq!(count(&stored, "first follow-up"), 1, "{stored:?}");
        assert_eq!(count(&stored, "second follow-up"), 1, "{stored:?}");
    });
}

/// A row another agent sent between two turns is not a turn a restart cut off:
/// reloading it writes nothing, and the model reads it with the next message.
#[test]
fn a_row_sent_between_turns_is_read_without_closing_it_as_interrupted() {
    run_channel_dispatch_test(|| async {
        let tmp = tempfile::TempDir::new().unwrap();
        let backend = Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        let key = conversation_history_key(&user_message("m0", ""));
        let provider = Arc::new(RecordingProvider::default());
        let ctx = test_channel_ctx_with_backend_channel_and_provider(
            Arc::clone(&backend) as Arc<dyn SessionBackend>,
            Arc::new(RecordingChannel::default()),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            50_000,
        );

        process_channel_message(
            Arc::clone(&ctx),
            user_message("m1", "first question"),
            CancellationToken::new(),
        )
        .await;
        // Past the cold-start cap, so a reload that rewrites would truncate.
        for index in 0..MAX_CHANNEL_HISTORY {
            backend
                .append(&key, &ChatMessage::assistant(format!("filler {index}")))
                .unwrap();
        }
        backend
            .append(&key, &ChatMessage::user("SENT between turns"))
            .unwrap();
        let before = backend.load(&key).len();
        process_channel_message(
            ctx,
            user_message("m2", "second question"),
            CancellationToken::new(),
        )
        .await;

        let stored = backend.load(&key);
        assert_eq!(stored.len(), before + 2, "{stored:?}");
        assert!(
            stored
                .iter()
                .all(|row| !row.content.contains("[Session interrupted")),
            "{stored:?}"
        );
        let request = provider
            .requests
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("the second turn reaches the model");
        let last = request.last().unwrap();
        assert_eq!(last.role, "user");
        assert!(last.content.contains("SENT between turns"), "{request:?}");
        assert!(last.content.contains("second question"), "{request:?}");
    });
}

/// A tracked context whose store holds one exchange and the turn's inbound row.
fn admitted_turn(
    dir: &std::path::Path,
) -> (
    Arc<SqliteSessionBackend>,
    Arc<ChannelRuntimeContext>,
    AdmittedSenderTurn,
    String,
) {
    let backend = Arc::new(SqliteSessionBackend::new(dir).unwrap());
    let key = conversation_history_key(&user_message("m0", ""));
    backend.append(&key, &ChatMessage::user("asked")).unwrap();
    backend
        .append(&key, &ChatMessage::assistant("answered"))
        .unwrap();
    let ctx = test_channel_ctx_with_backend_channel_and_provider(
        Arc::clone(&backend) as Arc<dyn SessionBackend>,
        Arc::new(RecordingChannel::default()),
        Arc::new(RecordingProvider::default()),
        50_000,
    );
    let admitted =
        append_sender_turn_admitted(ctx.as_ref(), &key, ChatMessage::user("inbound"), true)
            .expect("admitted");
    (backend, ctx, admitted, key)
}

/// A trim from a turn whose session was reset must not bring the rows back.
#[test]
fn a_trim_after_a_reset_writes_nothing() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (backend, ctx, admitted, key) = admitted_turn(tmp.path());
    backend.clear_messages(&key).unwrap();
    backend.append(&key, &ChatMessage::user("fresh")).unwrap();

    assert!(resync_sender_history_after_trim(
        ctx.as_ref(),
        &key,
        &[ChatMessage::user("inbound")],
        true,
        &admitted.history,
        false,
        admitted.seen,
        &mut AdmittedRow::NotStored
    ));

    let stored: Vec<String> = backend.load(&key).into_iter().map(|m| m.content).collect();
    assert_eq!(stored, ["fresh"]);
}

/// The rollback removes this turn's row, not whatever was appended after it.
#[test]
fn a_rollback_keeps_a_row_appended_behind_the_orphan() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (backend, ctx, admitted, key) = admitted_turn(tmp.path());
    backend.append(&key, &ChatMessage::user("sent")).unwrap();
    backend.append(&key, &ChatMessage::user("inbound")).unwrap();

    assert!(rollback_orphan_user_turn(
        ctx.as_ref(),
        &key,
        "inbound",
        &admitted.row
    ));

    let stored: Vec<String> = backend.load(&key).into_iter().map(|m| m.content).collect();
    assert_eq!(stored, ["asked", "answered", "sent", "inbound"]);
}
