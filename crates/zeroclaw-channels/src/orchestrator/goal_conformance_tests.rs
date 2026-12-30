//! Goal continuity through the ordinary Matrix command and draft pipeline.

use std::{future::Future, path::Path, sync::Arc, time::Duration};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate, matchers::method};
use zeroclaw_api::{
    attribution::{Attributable, ChannelKind, Role},
    channel::{Channel, ChannelMessage, ProgressEvent, SendMessage},
    task::TaskStatus,
};
use zeroclaw_config::schema::{
    AliasedAgentConfig, Config, MatrixConfig, MatrixStreamMode, WireApi,
};
use zeroclaw_goal::{GoalAccountingState, GoalPauseReason, GoalResponse};
use zeroclaw_infra::{session_backend::SessionBackend, session_sqlite::SqliteSessionBackend};

const OBJECTIVE: &str = "Apply the selected option after asking the user to choose.";
const QUESTION: &str = "Please choose option A or B before I continue.";
const BLOCKER_DETAIL: &str = "Choose between [file:example.txt] and @room.";
const LITERAL_BLOCKER_DETAIL: &str =
    "Choose between &#91;file\\:example\\.txt\\] and @\u{200b}room\\.";
const ANSWER: &str = "Choose A.\nKeep the second line unchanged.";
const DETAILED_BLOCKER_NOTICE: &str = "goal-mode-paused-blocked-detail";
const COMPLETION: &str = "Option A is applied; the declared Goal is complete.";
const PREVIOUS_RESPONSE: &str = "The earlier request is complete.";

const CHILD_ENV: &str = "ZEROCLAW_MATRIX_GOAL_CONFORMANCE_CHILD";
// Give the isolated test threads the same stack budget as daemon workers.
const CHILD_STACK_BYTES: &str = "8388608";
const PHASE_ENV: &str = "ZEROCLAW_MATRIX_GOAL_CONFORMANCE_PHASE";
const PHASE_DATA_DIR_ENV: &str = "ZEROCLAW_MATRIX_GOAL_CONFORMANCE_DATA_DIR";
const PHASE_MOCK_URI_ENV: &str = "ZEROCLAW_MATRIX_GOAL_CONFORMANCE_MOCK_URI";

#[path = "goal_diagnostic_conformance_tests.rs"]
mod diagnostics;

#[path = "goal_cold_restore_tests.rs"]
mod cold_restore;

#[path = "goal_recall_conformance_tests.rs"]
mod recall;

#[path = "goal_routing_conformance_tests.rs"]
mod routing;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionScenario {
    Answered,
    ResumeAfterIdle,
    ResumeAfterBusy,
    PlainThenAnswered,
    AnswerMatchesObjective,
    PrefixMatchesObjective,
    RepeatedOutput,
    ApprovalStop,
}

impl SessionScenario {
    fn uses_repeated_tools(self) -> bool {
        matches!(self, Self::RepeatedOutput | Self::ApprovalStop)
    }

    fn objective(self) -> &'static str {
        if self == Self::AnswerMatchesObjective {
            ANSWER
        } else {
            OBJECTIVE
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeliveryKind {
    Message,
    Draft,
    Edit,
    Progress,
    Final,
}

/// Record native channel calls without interpreting or filtering their text.
struct RecordingMatrix {
    mode: MatrixStreamMode,
    events: tokio::sync::Mutex<Vec<(DeliveryKind, String)>>,
}

impl Attributable for RecordingMatrix {
    fn role(&self) -> Role {
        Role::Channel(ChannelKind::Matrix)
    }

    fn alias(&self) -> &str {
        "goal-test"
    }
}

#[async_trait]
impl Channel for RecordingMatrix {
    fn name(&self) -> &str {
        "matrix"
    }

    async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
        self.events
            .lock()
            .await
            .push((DeliveryKind::Message, message.content.clone()));
        Ok(())
    }

    async fn send_final(&self, message: &SendMessage) -> anyhow::Result<()> {
        self.events
            .lock()
            .await
            .push((DeliveryKind::Final, message.content.clone()));
        Ok(())
    }

    async fn listen(&self, _tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        Ok(())
    }

    async fn request_approval(
        &self,
        _recipient: &str,
        request: &zeroclaw_api::channel::ChannelApprovalRequest,
    ) -> anyhow::Result<Option<zeroclaw_api::channel::ChannelApprovalResponse>> {
        Ok((request.tool_name == "shell"
            && request
                .raw_arguments
                .as_ref()
                .is_some_and(|args| args["command"] == "pwd"))
        .then_some(zeroclaw_api::channel::ChannelApprovalResponse::Deny))
    }

    fn supports_draft_updates(&self) -> bool {
        self.mode != MatrixStreamMode::Off
    }

    fn supports_multi_message_streaming(&self) -> bool {
        self.mode == MatrixStreamMode::MultiMessage
    }

    async fn send_draft(&self, message: &SendMessage) -> anyhow::Result<Option<String>> {
        self.events
            .lock()
            .await
            .push((DeliveryKind::Draft, message.content.clone()));
        Ok(Some("goal-draft".to_owned()))
    }

    async fn update_draft(&self, _recipient: &str, _id: &str, text: &str) -> anyhow::Result<()> {
        self.events
            .lock()
            .await
            .push((DeliveryKind::Edit, text.to_owned()));
        Ok(())
    }

    async fn update_draft_progress(
        &self,
        _recipient: &str,
        _id: &str,
        text: &str,
    ) -> anyhow::Result<()> {
        self.events
            .lock()
            .await
            .push((DeliveryKind::Progress, text.to_owned()));
        Ok(())
    }

    async fn update_draft_lifecycle(
        &self,
        _recipient: &str,
        _id: &str,
        event: ProgressEvent,
    ) -> anyhow::Result<()> {
        self.events
            .lock()
            .await
            .push((DeliveryKind::Progress, format!("{event:?}")));
        Ok(())
    }

    async fn finalize_draft(
        &self,
        _recipient: &str,
        _id: &str,
        text: &str,
        _suppress_voice: bool,
    ) -> anyhow::Result<()> {
        self.events
            .lock()
            .await
            .push((DeliveryKind::Final, text.to_owned()));
        Ok(())
    }
}

/// Script decisions solely for boundary testing, not live verifier evaluation.
struct ModelResponses;

struct RepeatResponses {
    calls: std::sync::atomic::AtomicUsize,
    approval: bool,
}

impl Respond for RepeatResponses {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let index = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if !self.approval && index >= 4 {
            assert!(
                index < 6,
                "only a final answer and its verification may follow"
            );
            assert_eq!(
                body["model"],
                if index == 4 {
                    "goal-worker"
                } else {
                    "goal-verifier"
                }
            );
            return BudgetModelResponses.respond(request);
        }
        assert_eq!(body["model"], "goal-worker");
        let (name, args) = if self.approval {
            assert!(index < 2, "no successor call after approval refusal");
            ("shell", json!({"command":"pwd"}))
        } else {
            ("fixture_echo", json!({"sequence":index}))
        };
        let call = json!({"id":format!("repeat-{index}"),"type":"function",
            "function":{"name":name,"arguments":args.to_string()}});
        let usage = json!({"prompt_tokens":10,"completion_tokens":2,"total_tokens":12});
        if body["stream"] == true {
            let mut call = call;
            call["index"] = json!(0);
            let chunk =
                json!({"choices":[{"index":0,"delta":{"tool_calls":[call]},"finish_reason":null}]});
            let finish = json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
            let totals = json!({"choices":[],"usage":usage});
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(format!(
                    "data: {chunk}\n\ndata: {finish}\n\ndata: {totals}\n\ndata: [DONE]\n\n"
                ))
        } else {
            ResponseTemplate::new(200).set_body_json(json!({
                "choices":[{"message":{"role":"assistant","content":null,"tool_calls":[call]},"finish_reason":"tool_calls"}],
                "usage":usage
            }))
        }
    }
}

struct CheckpointEcho {
    approval: bool,
}
zeroclaw_api::mock_tool_attribution!(CheckpointEcho);

#[async_trait]
impl zeroclaw_api::tool::Tool for CheckpointEcho {
    fn name(&self) -> &str {
        if self.approval {
            "shell"
        } else {
            "fixture_echo"
        }
    }
    fn description(&self) -> &str {
        "Return fixed test evidence without side effects."
    }
    fn parameters_schema(&self) -> Value {
        if self.approval {
            json!({"type":"object","properties":{"command":{"type":"string"}}})
        } else {
            json!({"type":"object","properties":{"sequence":{"type":"integer"}}})
        }
    }
    async fn execute(&self, _: Value) -> anyhow::Result<zeroclaw_api::tool::ToolResult> {
        assert!(
            !self.approval,
            "A denied fixture shell call must not execute"
        );
        Ok(zeroclaw_api::tool::ToolResult {
            success: true,
            output: "fixed echo evidence".into(),
            error: None,
        })
    }
}

impl Respond for ModelResponses {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        Self::with_blocker(request, QUESTION)
    }
}

impl ModelResponses {
    fn with_blocker(request: &Request, blocker: &str) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let messages = body["messages"].as_array().unwrap();
        let answered = messages
            .iter()
            .any(|row| row["role"] == "assistant" && row["content"] == QUESTION)
            && messages
                .iter()
                .any(|row| row["role"] == "user" && row["content"] == ANSWER);
        let text = if body["model"] == "goal-verifier" {
            if messages.iter().any(|row| {
                row["content"]
                    .as_str()
                    .is_some_and(|text| text.contains(COMPLETION))
            }) {
                json!({"decision":"complete","reason":"The declared criterion is met.","blockers":[]}).to_string()
            } else {
                json!({"decision":"blocked","reason":"User choice is required.","blockers":[{"kind":"needs_user_input","message":blocker}]}).to_string()
            }
        } else if answered {
            COMPLETION.to_owned()
        } else {
            QUESTION.to_owned()
        };
        model_response(&text, body["stream"] == true)
    }
}

struct BudgetModelResponses;

impl Respond for BudgetModelResponses {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let text = if body["model"] == "goal-verifier" {
            json!({"decision":"complete","reason":"The declared criterion is met.","blockers":[]})
                .to_string()
        } else {
            COMPLETION.to_owned()
        };
        model_response(&text, body["stream"] == true)
    }
}

fn model_response(text: &str, streaming: bool) -> ResponseTemplate {
    let usage = json!({"prompt_tokens":10,"completion_tokens":2,"total_tokens":12});
    if streaming {
        let chunk = json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]});
        let finish = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
        let totals = json!({"choices":[],"usage":usage});
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(format!(
                "data: {chunk}\n\ndata: {finish}\n\ndata: {totals}\n\ndata: [DONE]\n\n"
            ))
    } else {
        ResponseTemplate::new(200).set_body_json(json!({
                "choices":[{"message":{"role":"assistant","content":text},"finish_reason":"stop"}],"usage":usage
            }))
    }
}

async fn isolated(test_name: &str) -> bool {
    if std::env::var(CHILD_ENV).as_deref() == Ok(test_name) {
        return false;
    }
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .arg(test_name)
        .arg("--exact")
        .arg("--test-threads=1")
        .env(CHILD_ENV, test_name)
        .env("RUST_MIN_STACK", CHILD_STACK_BYTES)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let status = tokio::time::timeout(Duration::from_secs(60), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(
        status.success(),
        "isolated Matrix conformance failed: {status}"
    );
    true
}

/// Re-execute one named phase while the parent retains the durable directory
/// and mock-provider server. `parent_work` supplies deterministic cross-process
/// handshakes without weakening the shared 60-second child bound.
async fn isolated_phase<F>(
    test_name: &str,
    phase: &str,
    data_dir: &Path,
    mock_uri: &str,
    parent_work: F,
) where
    F: Future<Output = ()>,
{
    assert_ne!(
        std::env::var(CHILD_ENV).as_deref(),
        Ok(test_name),
        "phase coordinator must run only in the parent test process"
    );
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .arg(test_name)
        .arg("--exact")
        .arg("--test-threads=1")
        .env(CHILD_ENV, test_name)
        .env("RUST_MIN_STACK", CHILD_STACK_BYTES)
        .env(PHASE_ENV, phase)
        .env(PHASE_DATA_DIR_ENV, data_dir)
        .env(PHASE_MOCK_URI_ENV, mock_uri)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let status = tokio::time::timeout(Duration::from_secs(60), async {
        let (status, ()) = tokio::join!(child.wait(), parent_work);
        status
    })
    .await
    .unwrap()
    .unwrap();
    assert!(
        status.success(),
        "isolated Matrix phase {phase} failed: {status}"
    );
}

fn fixture_notice(key: &str) -> String {
    if key == DETAILED_BLOCKER_NOTICE {
        zeroclaw_runtime::i18n::get_required_cli_string_with_args(
            key,
            &[("detail", LITERAL_BLOCKER_DETAIL)],
        )
    } else {
        zeroclaw_runtime::i18n::get_required_cli_string(key)
    }
}

async fn wait_for_notice(channel: &RecordingMatrix, key: &str) {
    let notice = fixture_notice(key);
    let delivered = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if channel
                .events
                .lock()
                .await
                .iter()
                .any(|(kind, text)| *kind == DeliveryKind::Message && text == &notice)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        delivered.is_ok(),
        "Matrix did not deliver {key}; recorded events: {:?}",
        channel.events.lock().await
    );
}

fn message(id: &str, content: &str) -> ChannelMessage {
    let mut message = ChannelMessage::new(
        id,
        "@goal-test:example.org",
        "!goal-test:example.org",
        content,
        "matrix",
        1,
    );
    message.channel_alias = Some("goal-test".to_owned());
    message
}

/// Keep recovery authority in the existing daemon owner, even in this fixture.
async fn boot_daemon(
    config: Config,
) -> tokio::task::JoinHandle<anyhow::Result<zeroclaw_runtime::daemon::DaemonExit>> {
    let mut registry = zeroclaw_runtime::daemon::DaemonRegistry::new();
    registry.register_gateway(Box::new(|_, _, _, _, _, controls, _, _, _, _| {
        Box::pin(async move {
            let mut shutdown = controls.unwrap().shutdown_tx.subscribe();
            while !*shutdown.borrow_and_update() {
                if shutdown.changed().await.is_err() {
                    break;
                }
            }
            Ok(())
        })
    }));
    // The registry starts no network server. All daemon state is temporary;
    // only this isolated child installs signal handlers and global owners.
    let daemon = zeroclaw_spawn::spawn!(Box::pin(zeroclaw_runtime::daemon::run(
        config,
        "127.0.0.1".to_owned(),
        0,
        registry,
        false,
        false,
    )));
    tokio::time::timeout(Duration::from_secs(10), async {
        while zeroclaw_runtime::control_plane::control_plane().is_none() {
            assert!(!daemon.is_finished(), "fixture daemon ended before boot");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fixture daemon must initialize its canonical control plane");
    daemon
}

async fn scenario(test_name: &str, mode: MatrixStreamMode, scenario: SessionScenario) {
    if isolated(test_name).await {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    if scenario.uses_repeated_tools() {
        Mock::given(method("POST"))
            .respond_with(RepeatResponses {
                calls: Default::default(),
                approval: scenario == SessionScenario::ApprovalStop,
            })
            .mount(&server)
            .await;
    } else {
        Mock::given(method("POST"))
            .respond_with(|request: &Request| ModelResponses::with_blocker(request, BLOCKER_DETAIL))
            .mount(&server)
            .await;
    }
    let mut config = Config {
        data_dir: tmp.path().to_path_buf(),
        config_path: tmp.path().join("config.toml"),
        ..Default::default()
    };
    config.goal.enabled = true;
    config.heartbeat.enabled = false;
    config.scheduler.enabled = false;
    config.goal.verifier.model_provider = "openai.goal-test".into();
    config.goal.verifier.model = Some("goal-verifier".into());
    let slot = config
        .providers
        .models
        .ensure("openai", "goal-test")
        .unwrap();
    slot.api_key = Some("test-key".into());
    slot.uri = Some(server.uri());
    slot.kind = Some("openai-compatible".into());
    slot.wire_api = Some(WireApi::ChatCompletions);
    slot.model = Some("goal-worker".into());
    slot.live_pricing = false;
    let mut agent_config = AliasedAgentConfig {
        enabled: true,
        channels: vec!["matrix.goal-test".into()],
        model_provider: "openai.goal-test".into(),
        ..Default::default()
    };
    if scenario.uses_repeated_tools() {
        agent_config.risk_profile = "local-stop".into();
        config.pacing.loop_detection_min_elapsed_secs = Some(0);
        config.risk_profiles.insert(
            "local-stop".into(),
            zeroclaw_config::schema::RiskProfileConfig {
                auto_approve: vec!["fixture_echo".into()],
                always_ask: vec!["shell".into()],
                ..Default::default()
            },
        );
    }
    config.agents.insert("test".into(), agent_config.clone());
    config.channels.matrix.insert(
        "goal-test".into(),
        MatrixConfig {
            enabled: true,
            stream_mode: mode,
            draft_update_interval_ms: 50,
            ..Default::default()
        },
    );
    let daemon = boot_daemon(config.clone()).await;
    let (provider, provider_ref, model, _) =
        zeroclaw_runtime::agent::agent::build_session_model_provider(
            &config,
            "openai.goal-test",
            Some("goal-worker"),
        )
        .unwrap();
    let backend = Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
    let channel = Arc::new(RecordingMatrix {
        mode,
        events: Default::default(),
    });
    let mut context = super::test_channel_ctx_with_backend_channel_and_provider(
        backend.clone(),
        channel.clone(),
        provider.into(),
        0,
    );
    let ctx = Arc::get_mut(&mut context).unwrap();
    ctx.model_provider_ref = Arc::new(provider_ref);
    ctx.model = Arc::new(model);
    ctx.agent_cfg = Arc::new(agent_config);
    ctx.workspace_dir = Arc::new(tmp.path().to_path_buf());
    if scenario.uses_repeated_tools() {
        ctx.pacing = config.pacing.clone();
        ctx.max_tool_iterations = 6;
        ctx.approval_manager = Arc::new(
            zeroclaw_runtime::approval::ApprovalManager::for_non_interactive(
                &config.risk_profiles["local-stop"],
            ),
        );
        ctx.tools_registry = Arc::new(
            zeroclaw_runtime::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CheckpointEcho {
                    approval: scenario == SessionScenario::ApprovalStop,
                },
            )]),
        );
    }
    ctx.prompt_config = Arc::new(config.clone());
    ctx.live_config = zeroclaw_config::live::LiveConfig::new(config).handle();

    let objective = scenario.objective();
    let start = message("start", &format!("/goal start --unlimited {objective}"));
    let history_key = super::runtime_conversation_history_key(&context, &start);
    assert!(backend.load(&history_key).is_empty());
    if scenario == SessionScenario::PrefixMatchesObjective {
        // Seed the completed turn through the ordinary canonical append path,
        // which updates both durable history and the live conversation cache.
        for row in [
            zeroclaw_api::model_provider::ChatMessage::user(objective),
            zeroclaw_api::model_provider::ChatMessage::assistant(PREVIOUS_RESPONSE),
        ] {
            super::append_sender_turn_durably(&context, &history_key, row).unwrap();
        }
    }
    super::process_channel_message(context.clone(), start, CancellationToken::new()).await;
    if scenario.uses_repeated_tools() {
        if scenario == SessionScenario::RepeatedOutput {
            wait_for_notice(&channel, "goal-mode-completed").await;
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 6);
            let last_worker: Value = serde_json::from_slice(&requests[4].body).unwrap();
            let results: Vec<_> = last_worker["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["role"] == "tool")
                .collect();
            assert_eq!(results.len(), 4);
            for (index, row) in results.iter().enumerate() {
                assert_eq!(row["tool_call_id"], format!("repeat-{index}"));
                assert!(
                    row["content"]
                        .as_str()
                        .unwrap()
                        .contains("fixed echo evidence")
                );
            }
        } else {
            let key = "goal-mode-paused-tool-approval";
            wait_for_notice(&channel, key).await;
            let notice = zeroclaw_runtime::i18n::get_required_cli_string(key);
            {
                let events = channel.events.lock().await;
                let index = events.iter().position(|(_, text)| text == &notice).unwrap();
                assert!(
                    events[..index].iter().any(|(kind, text)| {
                        *kind == DeliveryKind::Message
                            && text.contains("repeated prompt-required tool call")
                    }),
                    "{events:?}"
                );
            }
            let rows = backend.load(&history_key);
            let results: Vec<_> = rows.iter().filter(|row| row.role == "tool").collect();
            assert_eq!(results.len(), 1, "{rows:?}");
            assert!(results[0].content.contains("repeat-0"));
            assert_eq!(server.received_requests().await.unwrap().len(), 2);
        }
        shutdown_conformance_daemon(daemon).await;
        return;
    }
    wait_for_notice(&channel, DETAILED_BLOCKER_NOTICE).await;
    assert!(channel.events.lock().await.iter().any(|(kind, text)| {
        *kind == DeliveryKind::Message
            && text.contains(LITERAL_BLOCKER_DETAIL)
            && !text.contains("[file:")
            && !text.contains("@room")
    }));
    assert_turn_delivery(
        &channel,
        mode,
        "goal-mode-started",
        QUESTION,
        DETAILED_BLOCKER_NOTICE,
    )
    .await;
    let plane = zeroclaw_runtime::control_plane::control_plane().unwrap();
    let paused = plane
        .goal_store()
        .unwrap()
        .current_goal_for_session(&history_key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(paused.status, TaskStatus::Paused);
    let task_id = paused.id;
    let query = super::goal_execution::submit_matrix_goal(
        context.clone(),
        history_key.clone(),
        message("status", "/goal status"),
        zeroclaw_commands::goal::GoalCommand::Status,
    )
    .await
    .unwrap();
    let GoalResponse::Status(status) = query.response() else {
        panic!("{query_response:?}", query_response = query.response())
    };
    assert_eq!(status.pause_reason, Some(GoalPauseReason::NeedsUserInput));
    assert_eq!(status.accounting_state, GoalAccountingState::Complete);
    assert_eq!(status.usage_totals.as_ref().unwrap().total_tokens, 24);
    drop(query);

    if scenario == SessionScenario::PlainThenAnswered {
        channel.events.lock().await.clear();
        super::process_channel_message(
            context.clone(),
            message("plain-resume", "/goal resume"),
            CancellationToken::new(),
        )
        .await;
        wait_for_notice(&channel, DETAILED_BLOCKER_NOTICE).await;
        assert_turn_delivery(
            &channel,
            mode,
            "goal-mode-resumed",
            QUESTION,
            DETAILED_BLOCKER_NOTICE,
        )
        .await;
        let history = backend.load(&history_key);
        assert_eq!(history.len(), 2, "{history:?}");
        assert!(
            history
                .iter()
                .all(|row| { row.role == "assistant" && row.content == QUESTION }),
            "plain resume must retain both real replies and invent no user response: {history:?}"
        );
        let paused_again = plane
            .goal_store()
            .unwrap()
            .current_goal_for_session(&history_key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(paused_again.id, task_id);
        assert_eq!(paused_again.status, TaskStatus::Paused);
    }

    channel.events.lock().await.clear();
    let resume_message = message("resume", &format!("/goal resume {ANSWER}"));
    if matches!(
        scenario,
        SessionScenario::ResumeAfterIdle | SessionScenario::ResumeAfterBusy
    ) {
        // Observe completion without retiring the registered worker, so the
        // test exercises the idle fast path even with that stale ownership.
        let slot = super::foreground::goal_supervisor_slot(&context.persist_locks, &history_key);
        let supervisor = slot.lock().await.clone().unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !supervisor.worker_completed_for_session(&history_key).await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let foreground = super::foreground::foreground_lock(&context.persist_locks, &history_key);
        let busy = (scenario == SessionScenario::ResumeAfterBusy)
            .then(|| foreground.try_lock_owned().unwrap());
        let release_after_ack = async {
            if let Some(busy) = busy {
                wait_for_notice(&channel, "goal-mode-resume-wait-session").await;
                assert_eq!(server.received_requests().await.unwrap().len(), 2);
                let waiting = plane
                    .goal_store()
                    .unwrap()
                    .current_goal_for_session(&history_key)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(waiting.id, task_id);
                assert_eq!(waiting.status, TaskStatus::Paused);
                drop(busy);
            }
        };
        tokio::join!(
            super::process_channel_message(
                context.clone(),
                resume_message,
                CancellationToken::new(),
            ),
            release_after_ack,
        );
        if scenario == SessionScenario::ResumeAfterIdle {
            let resumed = fixture_notice("goal-mode-resumed");
            let events = channel.events.lock().await;
            assert!(
                matches!(events.first(), Some((DeliveryKind::Message, text))
                if text.lines().next() == Some(resumed.as_str())),
                "{events:?}"
            );
        }
    } else {
        super::process_channel_message(context.clone(), resume_message, CancellationToken::new())
            .await;
    }
    wait_for_notice(&channel, "goal-mode-completed").await;
    assert_turn_delivery(
        &channel,
        mode,
        "goal-mode-resumed",
        COMPLETION,
        "goal-mode-completed",
    )
    .await;
    let completed = plane
        .goal_store()
        .unwrap()
        .current_goal_for_session(&history_key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(completed.id, task_id);
    assert_eq!(completed.status, TaskStatus::Completed);
    let query = super::goal_execution::submit_matrix_goal(
        context,
        history_key.clone(),
        message("status", "/goal status"),
        zeroclaw_commands::goal::GoalCommand::Status,
    )
    .await
    .unwrap();
    let GoalResponse::Terminal(status) = query.response() else {
        panic!("unexpected completed status")
    };
    assert_eq!(status.accounting_state, GoalAccountingState::Complete);
    let plain_resume = scenario == SessionScenario::PlainThenAnswered;
    assert_eq!(
        status.usage_totals.as_ref().unwrap().total_tokens,
        if plain_resume { 72 } else { 48 }
    );
    drop(query);

    let history = backend.load(&history_key);
    let mut expected = Vec::new();
    if scenario == SessionScenario::PrefixMatchesObjective {
        expected.push(("user", objective));
        expected.push(("assistant", PREVIOUS_RESPONSE));
    }
    expected.push(("assistant", QUESTION));
    if plain_resume {
        expected.push(("assistant", QUESTION));
    }
    expected.extend([("user", ANSWER), ("assistant", COMPLETION)]);
    assert_eq!(history.len(), expected.len(), "{history:?}");
    for (row, (role, text)) in history.iter().zip(expected) {
        assert_eq!((row.role.as_str(), row.content.as_str()), (role, text));
    }
    assert!(history.iter().all(|row| row.role != "system"));
    assert_eq!(
        history
            .iter()
            .filter(|row| row.role == "user" && row.content == ANSWER)
            .count(),
        1
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        if plain_resume { 6 } else { 4 },
        "no successor after verified completion"
    );
    let first: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let rows = first["messages"].as_array().unwrap();
    assert_eq!(rows.iter().filter(|row| row["role"] == "system").count(), 1);
    assert_eq!(rows[0]["role"], "system");
    assert!(rows[0]["content"].as_str().unwrap().contains(objective));
    let user = rows.iter().find(|row| row["role"] != "system").unwrap();
    assert_eq!(user["role"], "user");
    assert!(user["content"].as_str().unwrap().ends_with(objective));
    if scenario == SessionScenario::PrefixMatchesObjective {
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert_eq!(rows[2]["role"], "assistant");
        assert_eq!(rows[2]["content"], PREVIOUS_RESPONSE);
        assert_eq!(rows[3]["role"], "user");
        assert_eq!(rows[3]["content"], objective);
    }
    for index in (1..requests.len()).step_by(2) {
        let verifier: Value = serde_json::from_slice(&requests[index].body).unwrap();
        assert_eq!(verifier["model"], "goal-verifier");
    }
    if plain_resume {
        let plain: Value = serde_json::from_slice(&requests[2].body).unwrap();
        let rows = plain["messages"].as_array().unwrap();
        assert!(
            rows.iter()
                .any(|row| row["role"] == "assistant" && row["content"] == QUESTION)
        );
        assert!(
            !rows
                .iter()
                .any(|row| row["role"] == "user" && row["content"] == ANSWER),
            "plain resume must not fabricate an answer"
        );
    }
    let resumed: Value = serde_json::from_slice(&requests[requests.len() - 2].body).unwrap();
    let rows = resumed["messages"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|row| row["role"] == "assistant" && row["content"] == QUESTION)
    );
    assert!(
        rows.iter()
            .any(|row| row["role"] == "user" && row["content"] == ANSWER)
    );
    shutdown_conformance_daemon(daemon).await;
}

async fn shutdown_conformance_daemon(
    daemon: tokio::task::JoinHandle<anyhow::Result<zeroclaw_runtime::daemon::DaemonExit>>,
) {
    // This runs only in the isolated Unix child; it cannot signal the parent
    // test harness or any operator daemon. Exercise cooperative teardown.
    let status = tokio::process::Command::new("kill")
        .args(["-TERM", &std::process::id().to_string()])
        .status()
        .await
        .unwrap();
    assert!(status.success());
    let exit = tokio::time::timeout(Duration::from_secs(10), daemon)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        exit,
        zeroclaw_runtime::daemon::DaemonExit::Shutdown
    ));
}

async fn assert_turn_delivery(
    channel: &RecordingMatrix,
    mode: MatrixStreamMode,
    admission: &str,
    candidate: &str,
    notice: &str,
) {
    let events = channel.events.lock().await;
    let admitted = zeroclaw_runtime::i18n::get_required_cli_string(admission);
    let queued_resume = [
        "goal-mode-resume-wait-goal",
        "goal-mode-resume-wait-session",
    ]
    .map(zeroclaw_runtime::i18n::get_required_cli_string);
    let queue_notices = events
        .iter()
        .enumerate()
        .filter(|(_, (kind, text))| *kind == DeliveryKind::Message && queued_resume.contains(text))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let admission_index = match queue_notices.as_slice() {
        [] => 0,
        [0] if admission == "goal-mode-resumed" => 1,
        _ => panic!("unexpected queued resume notice: {events:?}"),
    };
    assert!(
        matches!(events.get(admission_index), Some((DeliveryKind::Message, text))
            if text.lines().next() == Some(admitted.as_str())),
        "{events:?}"
    );
    let final_index = events
        .iter()
        .position(|(kind, text)| *kind == DeliveryKind::Final && text == candidate)
        .unwrap_or_else(|| panic!("missing original candidate: {events:?}"));
    assert_eq!(
        events
            .iter()
            .filter(|(kind, text)| *kind == DeliveryKind::Final && text == candidate)
            .count(),
        1
    );
    let notice = fixture_notice(notice);
    let notice_index = events
        .iter()
        .position(|(kind, text)| *kind == DeliveryKind::Message && text == &notice)
        .unwrap();
    assert!(
        admission_index < final_index && final_index < notice_index,
        "{events:?}"
    );
    if mode == MatrixStreamMode::Off {
        assert!(
            events
                .iter()
                .all(|(kind, _)| !matches!(kind, DeliveryKind::Draft | DeliveryKind::Edit))
        );
    } else {
        let draft_index = events
            .iter()
            .position(|(kind, _)| *kind == DeliveryKind::Draft)
            .unwrap();
        assert!(
            admission_index < draft_index && draft_index < final_index,
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|(kind, _)| matches!(kind, DeliveryKind::Edit | DeliveryKind::Progress)),
            "configured draft updates must survive: {events:?}"
        );
    }
}

#[tokio::test]
/// Distinct successful calls can return identical evidence without a loop stop.
async fn distinct_calls_with_identical_output_reach_verification_over_matrix() {
    scenario(
        "orchestrator::goal_conformance_tests::distinct_calls_with_identical_output_reach_verification_over_matrix",
        MatrixStreamMode::Off,
        SessionScenario::RepeatedOutput,
    )
    .await;
}

#[tokio::test]
/// A repeated denied shell request must not execute. The original denial
/// remains paired in history before the native notice is delivered.
async fn approval_repeat_local_stop_over_matrix() {
    scenario(
        "orchestrator::goal_conformance_tests::approval_repeat_local_stop_over_matrix",
        MatrixStreamMode::Off,
        SessionScenario::ApprovalStop,
    )
    .await;
}

#[tokio::test]
async fn idle_resume_is_direct_over_matrix() {
    scenario(
        "orchestrator::goal_conformance_tests::idle_resume_is_direct_over_matrix",
        MatrixStreamMode::SingleMessage,
        SessionScenario::ResumeAfterIdle,
    )
    .await;
}

#[tokio::test]
async fn busy_resume_names_the_session_wait_over_matrix() {
    scenario(
        "orchestrator::goal_conformance_tests::busy_resume_names_the_session_wait_over_matrix",
        MatrixStreamMode::SingleMessage,
        SessionScenario::ResumeAfterBusy,
    )
    .await;
}

#[tokio::test]
async fn matrix_goal_preserves_question_and_multiline_resume_without_streaming() {
    scenario("orchestrator::goal_conformance_tests::matrix_goal_preserves_question_and_multiline_resume_without_streaming", MatrixStreamMode::Off, SessionScenario::Answered).await;
}

#[tokio::test]
async fn matrix_goal_preserves_question_and_multiline_resume_with_partial_draft() {
    scenario("orchestrator::goal_conformance_tests::matrix_goal_preserves_question_and_multiline_resume_with_partial_draft", MatrixStreamMode::Partial, SessionScenario::Answered).await;
}

#[tokio::test]
async fn matrix_goal_preserves_question_and_multiline_resume_with_single_message() {
    scenario("orchestrator::goal_conformance_tests::matrix_goal_preserves_question_and_multiline_resume_with_single_message", MatrixStreamMode::SingleMessage, SessionScenario::Answered).await;
}

#[tokio::test]
async fn matrix_goal_preserves_question_and_multiline_resume_with_multi_message() {
    scenario("orchestrator::goal_conformance_tests::matrix_goal_preserves_question_and_multiline_resume_with_multi_message", MatrixStreamMode::MultiMessage, SessionScenario::Answered).await;
}

#[tokio::test]
async fn matrix_goal_preserves_plain_resume_without_answer() {
    scenario(
        "orchestrator::goal_conformance_tests::matrix_goal_preserves_plain_resume_without_answer",
        MatrixStreamMode::SingleMessage,
        SessionScenario::PlainThenAnswered,
    )
    .await;
}

#[tokio::test]
async fn matrix_goal_preserves_an_answer_equal_to_the_objective() {
    scenario("orchestrator::goal_conformance_tests::matrix_goal_preserves_an_answer_equal_to_the_objective", MatrixStreamMode::SingleMessage, SessionScenario::AnswerMatchesObjective).await;
}

#[tokio::test]
async fn matrix_goal_preserves_a_canonical_user_prefix_equal_to_the_objective() {
    scenario("orchestrator::goal_conformance_tests::matrix_goal_preserves_a_canonical_user_prefix_equal_to_the_objective", MatrixStreamMode::SingleMessage, SessionScenario::PrefixMatchesObjective).await;
}

#[derive(Default)]
struct UsageRecordingObserver {
    events: std::sync::Mutex<Vec<zeroclaw_api::observability_traits::ObserverEvent>>,
}

impl UsageRecordingObserver {
    fn take_events(&self) -> Vec<zeroclaw_api::observability_traits::ObserverEvent> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }
}

impl zeroclaw_api::observability_traits::Observer for UsageRecordingObserver {
    fn record_event(&self, event: &zeroclaw_api::observability_traits::ObserverEvent) {
        self.events.lock().unwrap().push(event.clone());
    }

    fn record_metric(&self, _metric: &zeroclaw_api::observability_traits::ObserverMetric) {}

    fn name(&self) -> &str {
        "matrix-goal-usage"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn single_matrix_turn_usage(
    events: &[zeroclaw_api::observability_traits::ObserverEvent],
) -> (u64, u64) {
    use zeroclaw_api::observability_traits::ObserverEvent;

    let starts: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ObserverEvent::AgentStart {
                channel,
                agent_alias,
                turn_id,
                ..
            } => Some((channel, agent_alias, turn_id)),
            _ => None,
        })
        .collect();
    let ends: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ObserverEvent::AgentEnd {
                tokens_used,
                channel,
                agent_alias,
                turn_id,
                ..
            } => Some((tokens_used, channel, agent_alias, turn_id)),
            _ => None,
        })
        .collect();
    assert_eq!(starts.len(), 1, "expected one AgentStart: {events:?}");
    assert_eq!(ends.len(), 1, "expected one AgentEnd: {events:?}");
    let (start_channel, start_alias, start_turn_id) = starts[0];
    let (usage, end_channel, end_alias, end_turn_id) = ends[0];
    assert_eq!(start_channel.as_deref(), Some("matrix"));
    assert_eq!(end_channel, start_channel);
    assert_eq!(start_alias.as_deref(), Some("test"));
    assert_eq!(end_alias, start_alias);
    assert!(start_turn_id.is_some(), "AgentStart must carry a turn id");
    assert_eq!(end_turn_id, start_turn_id, "turn brackets must match");
    let usage = usage
        .as_ref()
        .expect("Matrix AgentEnd must report real provider usage");
    (usage.input_tokens, usage.output_tokens)
}

fn read_cost_records(data_dir: &Path) -> Vec<zeroclaw_config::cost::CostRecord> {
    std::fs::read_to_string(data_dir.join("state/costs.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn matrix_goal_parent_turn_reports_agent_end_usage_like_ordinary() {
    const TEST: &str = "orchestrator::goal_conformance_tests::matrix_goal_parent_turn_reports_agent_end_usage_like_ordinary";
    const PRECHECK_MARKER: &str = "Decide whether the assistant should send any visible reply";
    if isolated(TEST).await {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            if body["messages"][1]["content"]
                .as_str()
                .is_some_and(|text| text.starts_with(PRECHECK_MARKER))
            {
                ResponseTemplate::new(200).set_body_json(json!({
                    "choices":[{"message":{"role":"assistant","content":"REPLY"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}
                }))
            } else {
                ModelResponses.respond(request)
            }
        })
        .mount(&server)
        .await;
    let mut config = Config {
        data_dir: tmp.path().to_path_buf(),
        config_path: tmp.path().join("config.toml"),
        ..Default::default()
    };
    config.goal.enabled = true;
    config.cost.enabled = true;
    config.heartbeat.enabled = false;
    config.scheduler.enabled = false;
    config.goal.verifier.model_provider = "openai.goal-test".into();
    config.goal.verifier.model = Some("goal-verifier".into());
    let profile = config
        .providers
        .models
        .ensure("openai", "goal-test")
        .unwrap();
    profile.api_key = Some("test-key".into());
    profile.uri = Some(server.uri());
    profile.kind = Some("openai-compatible".into());
    profile.wire_api = Some(WireApi::ChatCompletions);
    profile.model = Some("goal-worker".into());
    profile.live_pricing = false;
    for model in ["goal-worker", "goal-verifier"] {
        profile.pricing.insert(format!("{model}.input"), 1.0);
        profile.pricing.insert(format!("{model}.output"), 2.0);
    }
    let agent_config = AliasedAgentConfig {
        enabled: true,
        channels: vec!["matrix.goal-test".into()],
        model_provider: "openai.goal-test".into(),
        ..Default::default()
    };
    config.agents.insert("test".into(), agent_config.clone());
    config.channels.matrix.insert(
        "goal-test".into(),
        MatrixConfig {
            enabled: true,
            stream_mode: MatrixStreamMode::Off,
            ..Default::default()
        },
    );

    let daemon = boot_daemon(config.clone()).await;
    let tracker = zeroclaw_runtime::cost::CostTracker::get_or_init_global_required(
        config.cost.clone(),
        &config.data_dir,
    )
    .unwrap();
    let pricing =
        Arc::new(zeroclaw_runtime::agent::cost::build_type_level_model_provider_pricing(&config));
    let (provider, provider_ref, model, _) =
        zeroclaw_runtime::agent::agent::build_session_model_provider(
            &config,
            "openai.goal-test",
            Some("goal-worker"),
        )
        .unwrap();
    let backend = Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
    let channel = Arc::new(RecordingMatrix {
        mode: MatrixStreamMode::Off,
        events: Default::default(),
    });
    let observer = Arc::new(UsageRecordingObserver::default());
    let mut context = super::test_channel_ctx_with_backend_channel_and_provider(
        backend,
        channel.clone(),
        provider.into(),
        0,
    );
    let ctx = Arc::get_mut(&mut context).unwrap();
    ctx.model_provider_ref = Arc::new(provider_ref);
    ctx.model = Arc::new(model);
    ctx.agent_cfg = Arc::new(agent_config);
    ctx.workspace_dir = Arc::new(tmp.path().to_path_buf());
    ctx.prompt_config = Arc::new(config.clone());
    ctx.live_config = zeroclaw_config::live::LiveConfig::new(config).handle();
    ctx.observer = observer.clone();
    ctx.cost_tracking = Some(super::ChannelCostTrackingState {
        tracker,
        model_provider_pricing: pricing,
        agent_alias: Arc::clone(&ctx.agent_alias),
    });

    let start = message(
        "usage-goal",
        &format!("/goal start --unlimited {OBJECTIVE}"),
    );
    let history_key = super::runtime_conversation_history_key(&context, &start);
    super::process_channel_message(context.clone(), start, CancellationToken::new()).await;
    wait_for_notice(&channel, "goal-mode-paused-blocked").await;
    let plane = zeroclaw_runtime::control_plane::control_plane().unwrap();
    let paused = plane
        .goal_store()
        .unwrap()
        .current_goal_for_session(&history_key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(paused.status, TaskStatus::Paused);
    let goal = plane
        .goal_store()
        .unwrap()
        .get_goal_task(&paused.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(goal.accounting_state, GoalAccountingState::Complete);

    let goal_usage = single_matrix_turn_usage(&observer.take_events());
    assert_eq!(goal_usage, (10, 2));
    let goal_records = read_cost_records(tmp.path());
    assert_eq!(
        goal_records.len(),
        2,
        "Goal attempts must record exactly once"
    );
    assert!(
        goal_records
            .iter()
            .all(|record| record.task_id.as_deref() == Some(paused.id.as_str())),
        "Goal records must be task-attributed: {goal_records:?}"
    );
    for model in ["goal-worker", "goal-verifier"] {
        assert_eq!(
            goal_records
                .iter()
                .filter(|record| record.usage.model == model)
                .count(),
            1,
            "each billable Goal attempt must have one canonical row"
        );
    }
    assert!(
        goal_records
            .iter()
            .all(|record| { record.usage.input_tokens == 10 && record.usage.output_tokens == 2 })
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 2);

    super::process_channel_message(
        context,
        message("usage-ordinary", "ordinary parity request"),
        CancellationToken::new(),
    )
    .await;
    let ordinary_usage = single_matrix_turn_usage(&observer.take_events());
    assert_eq!(ordinary_usage, (goal_usage.0 + 3, goal_usage.1 + 1));
    let all_records = read_cost_records(tmp.path());
    assert_eq!(all_records.len(), 4);
    assert_eq!(
        all_records
            .iter()
            .filter(|record| record.task_id.as_deref() == Some(paused.id.as_str()))
            .count(),
        2
    );
    let ordinary_records: Vec<_> = all_records
        .iter()
        .filter(|record| record.task_id.is_none())
        .collect();
    assert_eq!(ordinary_records.len(), 2);
    assert!(
        ordinary_records
            .iter()
            .all(|record| record.usage.model == "goal-worker")
    );
    let mut ordinary_attempt_usage: Vec<_> = ordinary_records
        .iter()
        .map(|record| (record.usage.input_tokens, record.usage.output_tokens))
        .collect();
    ordinary_attempt_usage.sort_unstable();
    assert_eq!(ordinary_attempt_usage, [(3, 1), goal_usage]);
    // An ordinary Matrix message that is not explicitly addressed first sends
    // the reply-intent precheck, then its parent request.
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        4,
        "two Goal requests, then the ordinary reply-intent precheck and parent request"
    );
    let precheck: Value = serde_json::from_slice(&requests[2].body).unwrap();
    let precheck_prompt = precheck["messages"][1]["content"].as_str().unwrap();
    assert!(
        precheck_prompt.starts_with(PRECHECK_MARKER),
        "the ordinary turn must send its reply-intent precheck first"
    );
    let parent: Value = serde_json::from_slice(&requests[3].body).unwrap();
    assert_eq!(parent["model"], "goal-worker");
    assert!(
        !parent["messages"].to_string().contains(PRECHECK_MARKER),
        "the ordinary turn's last request must be its parent request"
    );

    let status = tokio::process::Command::new("kill")
        .args(["-TERM", &std::process::id().to_string()])
        .status()
        .await
        .unwrap();
    assert!(status.success());
    let exit = tokio::time::timeout(Duration::from_secs(10), daemon)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        exit,
        zeroclaw_runtime::daemon::DaemonExit::Shutdown
    ));
}

/// Exercise the Matrix Goal boundary against the process-global ordinary cost
/// tracker.  Each case runs in the existing child process so the canonical
/// tracker identity and daemon control plane are fresh and isolated.
struct MatrixCostBudgetCase {
    test_name: &'static str,
    cost_enabled: bool,
    daily_limit_usd: f64,
    seed_cost_usd: Option<f64>,
    resume_after_raise: bool,
    expected_requests: usize,
    expected_goal_rows: usize,
    expected_status: TaskStatus,
    expected_pause: Option<GoalPauseReason>,
}

async fn matrix_goal_cost_budget_case(case: MatrixCostBudgetCase) {
    if isolated(case.test_name).await {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(BudgetModelResponses)
        .mount(&server)
        .await;
    let mut config = Config {
        data_dir: tmp.path().to_path_buf(),
        config_path: tmp.path().join("config.toml"),
        ..Default::default()
    };
    config.goal.enabled = true;
    config.cost.enabled = case.cost_enabled;
    config.cost.daily_limit_usd = case.daily_limit_usd;
    config.cost.monthly_limit_usd = 1.0;
    config.heartbeat.enabled = false;
    config.scheduler.enabled = false;
    config.goal.verifier.model_provider = "openai.goal-test".into();
    config.goal.verifier.model = Some("goal-verifier".into());
    let profile = config
        .providers
        .models
        .ensure("openai", "goal-test")
        .unwrap();
    profile.api_key = Some("test-key".into());
    profile.uri = Some(server.uri());
    profile.kind = Some("openai-compatible".into());
    profile.wire_api = Some(WireApi::ChatCompletions);
    profile.model = Some("goal-worker".into());
    profile.live_pricing = false;
    for model in ["goal-worker", "goal-verifier"] {
        profile.pricing.insert(format!("{model}.input"), 1.0);
        profile.pricing.insert(format!("{model}.output"), 2.0);
    }
    let agent_config = AliasedAgentConfig {
        enabled: true,
        channels: vec!["matrix.goal-test".into()],
        model_provider: "openai.goal-test".into(),
        ..Default::default()
    };
    config.agents.insert("test".into(), agent_config.clone());
    config.channels.matrix.insert(
        "goal-test".into(),
        MatrixConfig {
            enabled: true,
            stream_mode: MatrixStreamMode::Off,
            ..Default::default()
        },
    );

    // Seed an over-limit ordinary ledger row before disabling tracking for the
    // control case.  The tracker remains the canonical process-global owner.
    let tracker_config = zeroclaw_config::schema::CostConfig {
        enabled: true,
        daily_limit_usd: case.daily_limit_usd,
        monthly_limit_usd: 1.0,
        ..config.cost.clone()
    };
    let tracker = zeroclaw_runtime::cost::CostTracker::get_or_init_global_required(
        tracker_config,
        &config.data_dir,
    )
    .unwrap();
    if let Some(seed_cost_usd) = case.seed_cost_usd {
        tracker
            .record_usage_with_agent(
                zeroclaw_config::cost::TokenUsage::new(
                    "seed",
                    1_000_000,
                    0,
                    0,
                    seed_cost_usd,
                    0.0,
                    0.0,
                ),
                Some("test"),
            )
            .unwrap();
    }
    tracker.update_config(config.cost.clone());

    let daemon = boot_daemon(config.clone()).await;
    let (provider, provider_ref, model, _) =
        zeroclaw_runtime::agent::agent::build_session_model_provider(
            &config,
            "openai.goal-test",
            Some("goal-worker"),
        )
        .unwrap();
    let backend = Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
    let channel = Arc::new(RecordingMatrix {
        mode: MatrixStreamMode::Off,
        events: Default::default(),
    });
    let mut context = super::test_channel_ctx_with_backend_channel_and_provider(
        backend,
        channel.clone(),
        provider.into(),
        0,
    );
    let ctx = Arc::get_mut(&mut context).unwrap();
    ctx.model_provider_ref = Arc::new(provider_ref);
    ctx.model = Arc::new(model);
    ctx.agent_cfg = Arc::new(agent_config);
    ctx.workspace_dir = Arc::new(tmp.path().to_path_buf());
    ctx.prompt_config = Arc::new(config.clone());
    ctx.live_config = zeroclaw_config::live::LiveConfig::new(config.clone()).handle();
    let pricing =
        Arc::new(zeroclaw_runtime::agent::cost::build_type_level_model_provider_pricing(&config));
    if case.cost_enabled {
        ctx.cost_tracking = Some(super::ChannelCostTrackingState {
            tracker: Arc::clone(&tracker),
            model_provider_pricing: pricing,
            agent_alias: Arc::clone(&ctx.agent_alias),
        });
    }

    let start = message(
        "budget-goal",
        &format!("/goal start --unlimited {OBJECTIVE}"),
    );
    let history_key = super::runtime_conversation_history_key(&context, &start);
    super::process_channel_message(context.clone(), start, CancellationToken::new()).await;
    let plane = zeroclaw_runtime::control_plane::control_plane().unwrap();
    let first_state = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(task) = plane
                .goal_store()
                .unwrap()
                .current_goal_for_session(&history_key)
                .await
                .unwrap()
                && task.status != TaskStatus::Running
            {
                break task;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Goal must reach a terminal or paused state");
    if case.resume_after_raise {
        assert_eq!(first_state.status, TaskStatus::Paused);
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
        let initial_goal = plane
            .goal_store()
            .unwrap()
            .get_goal_task(&first_state.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            initial_goal.pause_reason,
            Some(GoalPauseReason::BudgetExhausted)
        );
        super::process_channel_message(
            context.clone(),
            message("resume-over-limit", "/goal resume"),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
        let initial_epoch = first_state.execution_epoch;
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let current_task = plane
                    .goal_store()
                    .unwrap()
                    .current_goal_for_session(&history_key)
                    .await
                    .unwrap()
                    .unwrap();
                if current_task.status == TaskStatus::Paused
                    && current_task.execution_epoch > initial_epoch
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("over-limit resume must commit a fresh paused execution");
        let mut raised = config.cost.clone();
        raised.daily_limit_usd = 1.0;
        tracker.update_config(raised);
        super::process_channel_message(
            context.clone(),
            message("resume-after-raise", "/goal resume"),
            CancellationToken::new(),
        )
        .await;
    }
    let final_state = if case.resume_after_raise {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(task) = plane
                    .goal_store()
                    .unwrap()
                    .current_goal_for_session(&history_key)
                    .await
                    .unwrap()
                    && task.status != TaskStatus::Running
                {
                    break task;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("resumed Goal must reach a terminal or paused state")
    } else {
        first_state
    };
    assert_eq!(final_state.status, case.expected_status);
    let goal = plane
        .goal_store()
        .unwrap()
        .get_goal_task(&final_state.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
    assert_eq!(goal.pause_reason, case.expected_pause);

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), case.expected_requests);
    let records = read_cost_records(tmp.path());
    assert_eq!(
        records
            .iter()
            .filter(|record| record.task_id.as_deref() == Some(final_state.id.as_str()))
            .count(),
        case.expected_goal_rows
    );
    assert_eq!(
        records
            .iter()
            .filter(|record| record.task_id.is_none())
            .count(),
        if case.seed_cost_usd.is_some() { 1 } else { 0 }
    );
    let candidate_count = channel
        .events
        .lock()
        .await
        .iter()
        .filter(|(kind, text)| *kind == DeliveryKind::Final && text == COMPLETION)
        .count();
    assert_eq!(candidate_count, 1, "Goal candidate must be delivered once");

    let status = tokio::process::Command::new("kill")
        .args(["-TERM", &std::process::id().to_string()])
        .status()
        .await
        .unwrap();
    assert!(status.success());
    let exit = tokio::time::timeout(Duration::from_secs(10), daemon)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        exit,
        zeroclaw_runtime::daemon::DaemonExit::Shutdown
    ));
}

#[tokio::test]
async fn matrix_goal_parent_respects_the_ordinary_daily_limit_without_a_request() {
    matrix_goal_cost_budget_case(MatrixCostBudgetCase {
        test_name: "orchestrator::goal_conformance_tests::matrix_goal_parent_respects_the_ordinary_daily_limit_without_a_request",
        cost_enabled: true,
        daily_limit_usd: 0.00001,
        seed_cost_usd: Some(0.00002),
        resume_after_raise: true,
        expected_requests: 2,
        expected_goal_rows: 2,
        expected_status: TaskStatus::Completed,
        expected_pause: None,
    })
    .await;
}

#[tokio::test]
async fn matrix_goal_verifier_respects_the_ordinary_daily_limit_after_parent_spend() {
    matrix_goal_cost_budget_case(MatrixCostBudgetCase {
        test_name: "orchestrator::goal_conformance_tests::matrix_goal_verifier_respects_the_ordinary_daily_limit_after_parent_spend",
        cost_enabled: true,
        daily_limit_usd: 0.00001,
        seed_cost_usd: None,
        resume_after_raise: false,
        expected_requests: 1,
        expected_goal_rows: 1,
        expected_status: TaskStatus::Paused,
        expected_pause: Some(GoalPauseReason::BudgetExhausted),
    })
    .await;
}

#[tokio::test]
async fn matrix_goal_ignores_ordinary_limits_when_cost_tracking_is_disabled() {
    matrix_goal_cost_budget_case(MatrixCostBudgetCase {
        test_name: "orchestrator::goal_conformance_tests::matrix_goal_ignores_ordinary_limits_when_cost_tracking_is_disabled",
        cost_enabled: false,
        daily_limit_usd: 0.00001,
        seed_cost_usd: Some(0.00002),
        resume_after_raise: false,
        expected_requests: 2,
        expected_goal_rows: 2,
        expected_status: TaskStatus::Completed,
        expected_pause: None,
    })
    .await;
}
