//! A channel turn stopped at `max_tool_iterations` must persist the same
//! transcript as any other turn: the user row stored once and without the
//! runtime `[turn-context]` preamble, and no synthetic summary prompt.

use super::super::*;
use super::*;
use zeroclaw_infra::session_backend::SessionBackend;

const LOOKUP: &str = "LOOKUP";

fn tool_call_id(row: &ChatMessage) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(&row.content)
        .ok()?
        .get("tool_call_id")?
        .as_str()
        .map(str::to_string)
}

fn carrier_ids(row: &ChatMessage) -> Vec<String> {
    serde_json::from_str::<serde_json::Value>(&row.content)
        .ok()
        .and_then(|value| value.get("tool_calls").cloned())
        .and_then(|calls| calls.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|call| {
            call.get("id")
                .and_then(|id| id.as_str())
                .map(str::to_string)
        })
        .collect()
}

/// The pairing rule strict OpenAI-compatible providers enforce: every `tool`
/// row answers a call of the assistant row that opened its run, and every
/// call is answered.
fn pairing_violation(messages: &[ChatMessage]) -> Option<String> {
    let mut open: Vec<String> = Vec::new();
    for (index, row) in messages.iter().enumerate() {
        match row.role.as_str() {
            "tool" => {
                let Some(id) = tool_call_id(row) else {
                    return Some(format!("messages[{index}]: tool row without tool_call_id"));
                };
                let Some(position) = open.iter().position(|open_id| *open_id == id) else {
                    return Some(format!("messages[{index}]: tool row answers no open call"));
                };
                open.remove(position);
            }
            _ => {
                if !open.is_empty() {
                    return Some(format!(
                        "messages[{index}]: calls left unanswered: {open:?}"
                    ));
                }
                if row.role == "assistant" {
                    open = carrier_ids(row);
                }
            }
        }
    }
    (!open.is_empty()).then(|| format!("calls left unanswered at the end: {open:?}"))
}

/// A native-tool provider that behaves like a strict OpenAI-compatible
/// endpoint: a turn whose user row says `LOOKUP` keeps calling a tool, the
/// tools-free max-iteration summary call gets a summary, and a request with
/// broken tool pairing is rejected with a 400.
#[derive(Default)]
struct StrictNativeToolProvider {
    calls: AtomicUsize,
    requests: std::sync::Mutex<Vec<Vec<ChatMessage>>>,
}

#[async_trait::async_trait]
impl ModelProvider for StrictNativeToolProvider {
    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        Ok("ok".to_string())
    }

    fn capabilities(&self) -> zeroclaw_api::model_provider::ProviderCapabilities {
        zeroclaw_api::model_provider::ProviderCapabilities {
            native_tool_calling: true,
            vision: false,
            prompt_caching: false,
            extended_thinking: false,
        }
    }

    async fn chat(
        &self,
        request: zeroclaw_providers::ChatRequest<'_>,
        model: &str,
        temperature: Option<f64>,
    ) -> anyhow::Result<zeroclaw_providers::ChatResponse> {
        if let Some(verdict) =
            answer_reply_intent_precheck_chat(self, &request, model, temperature).await
        {
            return verdict;
        }
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(request.messages.to_vec());
        if let Some(violation) = pairing_violation(request.messages) {
            anyhow::bail!("API error (400 Bad Request): {violation}");
        }
        let text = |text: &str| zeroclaw_providers::ChatResponse {
            text: Some(text.to_string()),
            tool_calls: Vec::new(),
            usage: None,
            reasoning_content: None,
        };
        if request.tools.is_none() {
            return Ok(text("Summary: the price lookup did not finish."));
        }
        let current = request
            .messages
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .map(|m| m.content.as_str())
            .unwrap_or_default();
        if current.contains(LOOKUP) {
            return Ok(zeroclaw_providers::ChatResponse {
                text: None,
                tool_calls: vec![zeroclaw_providers::ToolCall {
                    id: format!("call-{call}"),
                    name: "mock_price".to_string(),
                    arguments: r#"{"symbol":"BTC"}"#.to_string(),
                    extra_content: None,
                }],
                usage: None,
                reasoning_content: None,
            });
        }
        Ok(text("Answer: ok"))
    }
}

impl ::zeroclaw_api::attribution::Attributable for StrictNativeToolProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "StrictNativeToolProvider"
    }
}

fn user_message(id: &str, content: &str) -> zeroclaw_api::channel::ChannelMessage {
    zeroclaw_api::channel::ChannelMessage {
        id: id.to_string(),
        sender: "alice".to_string(),
        reply_target: "chat-max-iter".to_string(),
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

async fn last_reply(channel: &RecordingChannel) -> String {
    channel
        .sent_messages
        .lock()
        .await
        .last()
        .cloned()
        .unwrap_or_default()
}

#[test]
fn a_turn_stopped_at_the_iteration_cap_persists_a_clean_transcript() {
    run_channel_dispatch_test(|| async {
        let tmp = tempfile::TempDir::new().unwrap();
        let backend = Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        let channel_impl = Arc::new(RecordingChannel::default());
        let provider = Arc::new(StrictNativeToolProvider::default());
        let ctx = test_channel_ctx_with_backend_channel_and_provider(
            Arc::clone(&backend) as Arc<dyn SessionBackend>,
            channel_impl.clone(),
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            0,
        );
        let Ok(mut ctx) = Arc::try_unwrap(ctx) else {
            panic!("fresh context must be uniquely owned");
        };
        ctx.tools_registry = Arc::new(
            zeroclaw_runtime::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                MockPriceTool,
            )]),
        );
        ctx.max_tool_iterations = 2;
        ctx.pacing = zeroclaw_config::schema::PacingConfig {
            loop_detection_enabled: false,
            ..zeroclaw_config::schema::PacingConfig::default()
        };
        let ctx = Arc::new(ctx);

        // 1. A turn that keeps calling tools until the cap stops it.
        process_channel_message(
            ctx.clone(),
            user_message("m1", "Please LOOKUP the price, one call at a time"),
            CancellationToken::new(),
        )
        .await;
        let stopped = last_reply(&channel_impl).await;
        assert!(
            stopped.contains("Summary: the price lookup did not finish."),
            "the stopped turn must still deliver its summary: {stopped}"
        );

        // 2. The follow-up is accepted as first sent. For exact-prefix KV
        //    cache replay (#13549), the prior user turn replays its own saved
        //    `[turn-context]` preamble (`message_id=m1`) and the current turn
        //    carries its own (`message_id=m2`), with no stacking.
        let calls_before_follow_up = provider.calls.load(Ordering::SeqCst);
        process_channel_message(
            ctx.clone(),
            user_message("m2", "Thanks. Something else: what is 2+2?"),
            CancellationToken::new(),
        )
        .await;
        let follow_up = last_reply(&channel_impl).await;
        assert!(
            follow_up.contains("Answer: ok"),
            "the follow-up after a stopped turn must be answered: {follow_up}"
        );
        assert_eq!(
            provider.calls.load(Ordering::SeqCst),
            calls_before_follow_up + 1,
            "the follow-up must be accepted as first sent"
        );
        let requests = provider.requests.lock().unwrap().clone();
        let follow_up_request = requests.last().unwrap();
        let with_preamble: Vec<_> = follow_up_request
            .iter()
            .filter(|m| m.content.contains("[turn-context]"))
            .collect();
        assert_eq!(
            with_preamble.len(),
            2,
            "each user turn must carry its own single runtime preamble: {follow_up_request:?}"
        );
        assert!(
            with_preamble[0].content.contains("message_id=m1")
                && with_preamble[0].content.contains("Please LOOKUP the price")
                && with_preamble[0].content.matches("[turn-context]").count() == 1,
            "the prior turn must replay only its own preamble: {:?}",
            with_preamble[0]
        );
        assert!(
            with_preamble[1].content.contains("message_id=m2")
                && with_preamble[1].content.contains("what is 2+2?")
                && with_preamble[1].content.matches("[turn-context]").count() == 1,
            "the current turn must carry only its own preamble: {:?}",
            with_preamble[1]
        );

        // 3. The stored transcript: no runtime preamble, no synthetic summary
        //    prompt, the stopped turn's user row stored once, tool rows paired.
        let key = conversation_history_key(&user_message("m2", ""));
        let stored = backend.load(&key);
        assert!(
            stored.iter().all(|m| !m.content.contains("[turn-context]")),
            "persisted history must never contain the runtime preamble: {stored:?}"
        );
        assert!(
            stored.iter().all(|m| {
                !zeroclaw_runtime::agent::history_trim::is_max_iteration_summary_prompt(&m.content)
            }),
            "the max-iteration summary prompt is not a user turn: {stored:?}"
        );
        assert_eq!(
            stored
                .iter()
                .filter(|m| m.role == "user" && m.content.contains("Please LOOKUP the price"))
                .count(),
            1,
            "the stopped turn's user row must be stored exactly once: {stored:?}"
        );
        assert!(
            pairing_violation(&stored).is_none(),
            "stored transcript must pair tool rows: {stored:?}"
        );
    });
}

#[test]
fn preamble_strip_and_summary_drop_target_the_current_turn_row() {
    let composed = "[turn-context] time=10:00 message_id=7\n\n[ts] real question";
    let summary_prompt = format!(
        "Agent exceeded maximum tool iterations (2){}",
        zeroclaw_runtime::agent::history_trim::MAX_ITERATION_SUMMARY_PROMPT_SUFFIX
    );
    let retained = vec![
        ChatMessage::user("[ts0] older turn"),
        ChatMessage::assistant("older answer"),
        ChatMessage::user(composed),
        ChatMessage::assistant(
            r#"{"content":null,"tool_calls":[{"id":"c","name":"t","arguments":"{}"}]}"#,
        ),
        ChatMessage::tool(r#"{"content":"r","tool_call_id":"c"}"#),
        ChatMessage::user(&summary_prompt),
    ];

    // A user-role row after the current turn is not overwritten; the row
    // that carries the preamble is the one restored.
    let cleaned = strip_volatile_preamble_before_persist(
        &retained,
        Some("[ts] real question"),
        Some(composed),
    );
    assert_eq!(cleaned[2].content, "[ts] real question");
    assert_eq!(cleaned[5].content, summary_prompt);

    let mut history = vec![ChatMessage::system("sys")];
    history.extend(retained);
    history.push(ChatMessage::assistant("summary"));
    drop_max_iteration_summary_prompts(&mut history, Some(composed));
    let roles_and_text: Vec<_> = history
        .iter()
        .map(|m| (m.role.as_str(), m.content.as_str()))
        .collect();
    assert_eq!(roles_and_text.len(), 7, "{roles_and_text:?}");
    assert_eq!(roles_and_text[3], ("user", composed));
    assert_eq!(roles_and_text[6], ("assistant", "summary"));
    assert!(
        history.iter().all(|m| {
            !zeroclaw_runtime::agent::history_trim::is_max_iteration_summary_prompt(&m.content)
        }),
        "{history:?}"
    );
}

#[test]
fn summary_drop_keeps_a_user_message_that_quotes_the_prompt() {
    // Only rows after the current turn are loop scaffolding; a sender who
    // pastes the prompt text keeps their message.
    let quoted = format!(
        "Agent exceeded maximum tool iterations (2){}",
        zeroclaw_runtime::agent::history_trim::MAX_ITERATION_SUMMARY_PROMPT_SUFFIX
    );
    let mut history = vec![
        ChatMessage::system("sys"),
        ChatMessage::user(&quoted),
        ChatMessage::assistant("answer"),
    ];
    drop_max_iteration_summary_prompts(&mut history, Some(&quoted));
    assert_eq!(history.len(), 3);
    assert_eq!(history[1].content, quoted);
}
