use super::super::*;
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use zeroclaw_config::autonomy::{DelegationMode, DelegationPolicy};
use zeroclaw_config::schema::{
    AliasedAgentConfig, Config, CustomModelProviderConfig, DelegateTargetConfig,
    ModelProviderConfig, RiskProfileConfig, RuntimeProfileConfig,
};
use zeroclaw_infra::session_backend::SessionBackend;

const WORKERS: [&str; 2] = ["w0", "w1"];
const BACKGROUND: &str = "bg";
const BACKGROUND_TASK: &str = "BACKGROUND-TASK";
const DEADLINE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Worker {
    Parallel,
    Background,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seen {
    Request,
    Held,
    HungUp,
    Answered,
}

#[derive(Default)]
struct WorkerModel {
    events: std::sync::Mutex<Vec<(Worker, Seen)>>,
}

impl WorkerModel {
    fn record(&self, worker: Worker, seen: Seen) {
        self.events.lock().unwrap().push((worker, seen));
    }

    fn count(&self, worker: Worker, seen: Seen) -> usize {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| **event == (worker, seen))
            .count()
    }
}

// Each worker's first request calls probe; the second waits for release or hang-up.
async fn start_worker_model(
    model: Arc<WorkerModel>,
    release: tokio::sync::watch::Receiver<bool>,
) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap());
    zeroclaw_spawn::spawn!(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let model = Arc::clone(&model);
            let release = release.clone();
            zeroclaw_spawn::spawn!(answer_worker(socket, model, release));
        }
    });
    uri
}

async fn answer_worker(
    mut socket: TcpStream,
    model: Arc<WorkerModel>,
    mut release: tokio::sync::watch::Receiver<bool>,
) {
    let body = read_request_body(&mut socket).await;
    let worker = if body.contains(BACKGROUND_TASK) {
        Worker::Background
    } else {
        Worker::Parallel
    };
    model.record(worker, Seen::Request);
    let request: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let probed = request["messages"]
        .as_array()
        .is_some_and(|messages| messages.iter().any(|message| message["role"] == "tool"));
    let message = if probed {
        model.record(worker, Seen::Held);
        tokio::select! {
            _ = release.wait_for(|released| *released) => {}
            () = closed_by_client(&mut socket) => {
                model.record(worker, Seen::HungUp);
                return;
            }
        }
        serde_json::json!({"content": "worker done"})
    } else {
        serde_json::json!({"content": null, "tool_calls": [{
            "id": "probe-call",
            "type": "function",
            "function": {"name": "probe", "arguments": "{}"}
        }]})
    };
    let body = serde_json::json!({"choices": [{"message": message}]}).to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
    if probed {
        model.record(worker, Seen::Answered);
    }
}

async fn read_request_body(socket: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        if let Some(head_end) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let body = &buf[head_end + 4..];
            if body.len() >= length {
                return String::from_utf8_lossy(&body[..length]).into_owned();
            }
        }
        match socket.read(&mut chunk).await {
            Ok(read) if read > 0 => buf.extend_from_slice(&chunk[..read]),
            _ => return String::new(),
        }
    }
}

async fn closed_by_client(socket: &mut TcpStream) {
    let mut scratch = [0_u8; 64];
    while let Ok(read) = socket.read(&mut scratch).await {
        if read == 0 {
            return;
        }
    }
}

struct ProbeTool {
    runs: Arc<AtomicUsize>,
}

zeroclaw_api::mock_tool_attribution!(ProbeTool);

#[async_trait::async_trait]
impl Tool for ProbeTool {
    fn name(&self) -> &str {
        "probe"
    }

    fn description(&self) -> &str {
        "Counts how often a worker runs it."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::ok("probed"))
    }
}

// A "fan out" turn starts one background delegate and one parallel fan-out.
struct FanOutProvider;

#[async_trait::async_trait]
impl ModelProvider for FanOutProvider {
    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        Ok("unused".to_string())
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
        let reply = |text: &str| zeroclaw_providers::ChatResponse {
            text: Some(text.to_string()),
            tool_calls: Vec::new(),
            usage: None,
            reasoning_content: None,
        };
        let last = request.messages.last();
        if last.is_some_and(|message| message.role == "tool") {
            return Ok(reply("parent done"));
        }
        if !last.is_some_and(|message| message.content.contains("fan out")) {
            return Ok(reply("plain answer"));
        }
        let delegate = |id: &str, arguments: serde_json::Value| zeroclaw_providers::ToolCall {
            id: id.to_string(),
            name: "delegate".to_string(),
            arguments: arguments.to_string(),
            extra_content: None,
        };
        Ok(zeroclaw_providers::ChatResponse {
            text: None,
            tool_calls: vec![
                delegate(
                    "background-call",
                    serde_json::json!({
                        "agent": BACKGROUND,
                        "prompt": BACKGROUND_TASK,
                        "background": true,
                    }),
                ),
                delegate(
                    "parallel-call",
                    serde_json::json!({"parallel": WORKERS, "prompt": "parallel research"}),
                ),
            ],
            usage: None,
            reasoning_content: None,
        })
    }
}

impl ::zeroclaw_api::attribution::Attributable for FanOutProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "FanOutProvider"
    }
}

fn delegate_config(dir: &std::path::Path, uri: &str) -> Arc<Config> {
    let mut config = Config {
        data_dir: dir.join("data"),
        config_path: dir.join("config.toml"),
        ..Config::default()
    };
    config.reliability.provider_retries = 0;
    config.providers.models.custom.insert(
        "local".to_string(),
        CustomModelProviderConfig {
            base: ModelProviderConfig {
                uri: Some(uri.to_string()),
                model: Some("test-model".to_string()),
                native_tools: Some(true),
                ..ModelProviderConfig::default()
            },
        },
    );
    config.runtime_profiles.insert(
        "agentic".to_string(),
        RuntimeProfileConfig {
            agentic: true,
            max_delegation_depth: 2,
            max_actions_per_hour: 1000,
            max_tool_iterations: 5,
            ..RuntimeProfileConfig::default()
        },
    );
    let targets: Vec<&str> = WORKERS.into_iter().chain([BACKGROUND]).collect();
    for alias in std::iter::once("caller").chain(targets.iter().copied()) {
        config.risk_profiles.insert(
            alias.to_string(),
            RiskProfileConfig {
                delegation_policy: DelegationPolicy {
                    mode: DelegationMode::Allow,
                },
                auto_approve: vec!["delegate".to_string(), "probe".to_string()],
                ..RiskProfileConfig::default()
            },
        );
        let delegates = if alias == "caller" {
            targets
                .iter()
                .map(|target| DelegateTargetConfig::bounded(*target))
                .collect()
        } else {
            Vec::new()
        };
        config.agents.insert(
            alias.to_string(),
            AliasedAgentConfig {
                risk_profile: alias.into(),
                runtime_profile: "agentic".into(),
                model_provider: "custom.local".into(),
                delegates,
                delegate_same_risk_profile: false,
                ..AliasedAgentConfig::default()
            },
        );
    }
    Arc::new(zeroclaw_config::migration::admit_test_input(&config))
}

fn message(sender: &str, content: &str) -> zeroclaw_api::channel::ChannelMessage {
    zeroclaw_api::channel::ChannelMessage {
        id: format!("{sender}-message"),
        sender: sender.to_string(),
        reply_target: format!("{sender}-chat"),
        content: content.to_string(),
        channel: "test-channel".into(),
        timestamp: 1,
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

async fn wait_until(what: &str, done: impl Fn() -> bool) {
    let waited = tokio::time::timeout(DEADLINE, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(waited.is_ok(), "timed out waiting until {what}");
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ending {
    Timeout,
    Stop,
    Complete,
}

fn run_fan_out_turn(ending: Ending) {
    run_channel_dispatch_test(move || async move {
        let temp = tempfile::TempDir::new().unwrap();
        let model = Arc::new(WorkerModel::default());
        let (release, release_rx) = tokio::sync::watch::channel(ending == Ending::Complete);
        let uri = start_worker_model(Arc::clone(&model), release_rx).await;
        let config = delegate_config(temp.path(), &uri);
        let authority = zeroclaw_runtime::LiveConfigAuthority::new((*config).clone());
        let lifecycle = authority.agent_lifecycle();
        let probe_runs = Arc::new(AtomicUsize::new(0));
        let caller_policy = SecurityPolicy::for_agent(&config, "caller").unwrap();
        let delegate = zeroclaw_runtime::tools::DelegateTool::from_config(
            Arc::clone(&config),
            "caller",
            Arc::new(caller_policy),
            zeroclaw_runtime::tools::delegate::DelegateBuildContext {
                parent_tools: Default::default(),
                runtime: Arc::new(zeroclaw_runtime::platform::NativeRuntime::new()),
                workspace_dir: temp.path().join("workspace"),
                memory: Arc::new(zeroclaw_memory::NoneMemory::new("caller")),
                live_config: None,
                execution_capability: Some(authority.execution_capability()),
            },
        );
        delegate
            .parent_tools_handle()
            .write()
            .push(Arc::new(ProbeTool {
                runs: Arc::clone(&probe_runs),
            }));

        let channel = Arc::new(RecordingChannel::default());
        let backend = Arc::new(SqliteSessionBackend::new(temp.path()).unwrap());
        let ctx = test_channel_ctx_with_backend_channel_and_provider(
            backend as Arc<dyn SessionBackend>,
            channel.clone(),
            Arc::new(FanOutProvider),
            0,
        );
        let Ok(mut ctx) = Arc::try_unwrap(ctx) else {
            panic!("fresh context must be uniquely owned");
        };
        ctx.tools_registry = Arc::new(
            zeroclaw_runtime::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                delegate,
            )]),
        );
        ctx.approval_manager = Arc::new(
            zeroclaw_runtime::approval::ApprovalManager::for_non_interactive(&RiskProfileConfig {
                auto_approve: vec!["delegate".to_string()],
                ..RiskProfileConfig::default()
            }),
        );
        // Long enough for every worker to hold a request first, even on a loaded runner.
        ctx.message_timeout_secs = if ending == Ending::Timeout { 3 } else { 10 };
        ctx.pacing.message_timeout_scale_max = Some(1);
        let ctx = Arc::new(ctx);

        // Without a turn registration the orchestrator hands the turn the generation token itself.
        let generation = CancellationToken::new();
        let turn_token = if ending == Ending::Stop {
            generation.child_token()
        } else {
            generation.clone()
        };
        let turn = {
            let ctx = Arc::clone(&ctx);
            let turn_token = turn_token.clone();
            zeroclaw_spawn::spawn!(process_channel_message(
                ctx,
                message("alice", "please fan out"),
                turn_token
            ))
        };
        wait_until("every worker holds a request", || {
            model.count(Worker::Parallel, Seen::Held) == WORKERS.len()
                && model.count(Worker::Background, Seen::Held) == 1
        })
        .await;
        if ending == Ending::Stop {
            turn_token.cancel();
        }
        tokio::time::timeout(DEADLINE * 3, turn)
            .await
            .expect("the turn must end")
            .unwrap();

        let reply = last_reply(&channel).await;
        match ending {
            Ending::Complete => assert!(reply.contains("parent done"), "{reply}"),
            Ending::Timeout => assert!(
                reply.contains(&zeroclaw_runtime::i18n::get_required_cli_string(
                    "channel-runtime-task-deadline"
                )),
                "{reply}"
            ),
            Ending::Stop => assert!(!reply.contains("parent done"), "{reply}"),
        }

        if ending == Ending::Complete {
            assert_eq!(model.count(Worker::Parallel, Seen::HungUp), 0);
        } else {
            wait_until("in-flight worker requests are closed", || {
                model.count(Worker::Parallel, Seen::HungUp) == WORKERS.len()
            })
            .await;
        }
        wait_until("worker leases are released", || {
            WORKERS
                .iter()
                .all(|worker| lifecycle.active_turn_count(worker) == 0)
        })
        .await;

        if ending != Ending::Complete {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(
                model.count(Worker::Background, Seen::HungUp),
                0,
                "a background delegate must outlive the turn that started it"
            );
            assert_eq!(lifecycle.active_turn_count(BACKGROUND), 1);
            release.send(true).unwrap();
        }
        wait_until("the background delegate finishes", || {
            model.count(Worker::Background, Seen::Answered) == 1
                && lifecycle.active_turn_count(BACKGROUND) == 0
        })
        .await;

        assert_eq!(
            model.count(Worker::Parallel, Seen::Request),
            2 * WORKERS.len(),
            "a stopped worker must not start another model request"
        );
        assert_eq!(
            probe_runs.load(Ordering::SeqCst),
            WORKERS.len() + 1,
            "a stopped worker must not start another tool call"
        );

        assert!(
            !generation.is_cancelled(),
            "the channel generation must stay live"
        );
        process_channel_message(
            Arc::clone(&ctx),
            message("bob", "hello"),
            generation.clone(),
        )
        .await;
        let unrelated = last_reply(&channel).await;
        assert!(unrelated.contains("plain answer"), "{unrelated}");
    });
}

#[test]
fn timed_out_turn_cancels_its_parallel_delegate_workers() {
    run_fan_out_turn(Ending::Timeout);
}

#[test]
fn stopped_turn_cancels_its_parallel_delegate_workers() {
    run_fan_out_turn(Ending::Stop);
}

#[test]
fn completed_turn_keeps_its_parallel_delegate_results() {
    run_fan_out_turn(Ending::Complete);
}
