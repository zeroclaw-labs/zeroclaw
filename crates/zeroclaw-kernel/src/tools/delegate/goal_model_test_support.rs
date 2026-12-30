//! Shared Goal-accounting fixtures for kernel and native SOP tests.

use super::*;
use crate::control_plane::{ControlPlaneHandle, TaskKind, TaskRecord, TaskStatus};
use crate::platform::RuntimeAdapter;
use tempfile::TempDir;
use tokio::time::Instant;

/// Give a delegated call the same ledger tracker as its Goal fixture.
pub fn attach_goal_fixture_tracker(
    tool: &mut DelegateTool,
    tracker: Arc<crate::cost::CostTracker>,
) {
    tool.inherited_cost_tracker = Some(tracker);
}

pub struct DelegateTestRuntime;

impl RuntimeAdapter for DelegateTestRuntime {
    fn name(&self) -> &str {
        "delegate-test-runtime"
    }

    fn has_filesystem_access(&self) -> bool {
        true
    }

    fn storage_path(&self) -> PathBuf {
        std::env::temp_dir()
    }

    fn supports_long_running(&self) -> bool {
        false
    }

    fn shell_dialect(&self) -> crate::platform::ShellDialect {
        crate::platform::ShellDialect::Posix
    }

    fn build_shell_command(
        &self,
        command: &str,
        workspace_dir: &Path,
    ) -> anyhow::Result<tokio::process::Command> {
        let mut cmd = tokio::process::Command::new("echo");
        cmd.arg(command);
        cmd.current_dir(workspace_dir);
        Ok(cmd)
    }
}

pub struct LocalChatServer {
    pub uri: String,
    /// Connections whose client hung up while their reply was held on
    /// the gate: a caller that dropped its request mid-flight, which is
    /// what a cancelled tool loop does. Always zero for an ungated server.
    pub hung_up_before_release: Arc<std::sync::atomic::AtomicUsize>,
    pub _task: tokio::task::JoinHandle<()>,
}

impl LocalChatServer {
    /// A server with no gate, so nothing is ever held and nothing can
    /// hang up while held.
    pub fn ungated(uri: String, task: tokio::task::JoinHandle<()>) -> Self {
        Self {
            uri,
            hung_up_before_release: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            _task: task,
        }
    }
}

pub async fn read_http_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
    use tokio::io::AsyncReadExt;

    let mut buf = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let n = socket.read(&mut chunk).await.unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        let Some(header_end) = buf.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        if buf.len() >= header_end + 4 + content_length {
            break;
        }
    }
    buf
}

pub async fn write_json_response(socket: &mut tokio::net::TcpStream, body: serde_json::Value) {
    use tokio::io::AsyncWriteExt;

    let body = body.to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

/// Local OpenAI-compatible chat server serving the scripted responses in
/// order (one per request) and recording every raw request body. Extra
/// requests get an error body so a miscounted turn fails assertions
/// instead of hanging the test.
pub async fn start_scripted_chat_server(
    responses: &[serde_json::Value],
) -> (LocalChatServer, Arc<std::sync::Mutex<Vec<String>>>) {
    start_scripted_chat_server_released_by(responses, None).await
}

/// Like `start_scripted_chat_server`, but every response waits for one
/// `release.notify_one()` first, so a sub-agent served by it is still
/// running until the test lets it finish.
pub async fn start_scripted_chat_server_released_by(
    responses: &[serde_json::Value],
    release: Option<Arc<tokio::sync::Notify>>,
) -> (LocalChatServer, Arc<std::sync::Mutex<Vec<String>>>) {
    start_scripted_chat_server_observed(responses, release, None).await
}

pub async fn start_scripted_chat_server_observed(
    responses: &[serde_json::Value],
    release: Option<Arc<tokio::sync::Notify>>,
    received: Option<Arc<tokio::sync::Notify>>,
) -> (LocalChatServer, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap());
    let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured);
    let scripted: Arc<Vec<serde_json::Value>> = Arc::new(responses.to_vec());
    let hung_up = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hung_up_for_server = Arc::clone(&hung_up);
    let task = zeroclaw_spawn::spawn!(async move {
        let served = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let captured = Arc::clone(&captured_clone);
            let scripted = Arc::clone(&scripted);
            let served = Arc::clone(&served);
            let hung_up = Arc::clone(&hung_up_for_server);
            let gated = release.is_some();
            let release = release.clone();
            let received = received.clone();
            let serve = async move {
                let request = read_http_request(&mut socket).await;
                captured
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request).to_string());
                if let Some(received) = received {
                    received.notify_one();
                }
                let index = served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let response = scripted.get(index).cloned().unwrap_or_else(|| {
                    serde_json::json!({"error": {"message": "unexpected extra provider request"}})
                });
                if let Some(release) = &release {
                    // A held reply waits for the gate, unless the client
                    // hangs up first: that is the exit signal a cancelled
                    // caller gives, and it is counted instead of served.
                    tokio::select! {
                        () = release.notified() => {}
                        () = client_hung_up(&mut socket) => {
                            hung_up.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            return;
                        }
                    }
                }
                write_json_response(&mut socket, response).await;
            };
            // Held replies must not hold the listener: a gated server
            // serves its connections concurrently, so several callers can
            // be waiting on the gate at once. Ungated ones keep the
            // request order the scripted replies rely on.
            if gated {
                zeroclaw_spawn::spawn!(serve);
            } else {
                serve.await;
            }
        }
    });

    (
        LocalChatServer {
            uri,
            hung_up_before_release: hung_up,
            _task: task,
        },
        captured,
    )
}

/// Resolves once the peer closes `socket` (or it errors). Bytes the peer
/// sends while a reply is held are drained and ignored.
pub async fn client_hung_up(socket: &mut tokio::net::TcpStream) {
    let mut scratch = [0u8; 64];
    loop {
        if socket.readable().await.is_err() {
            return;
        }
        match socket.try_read(&mut scratch) {
            Ok(0) => return,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => return,
        }
    }
}

pub fn fallback_delegate_config(
    primary_uri: String,
    backup_uri: String,
    agentic: bool,
) -> (Arc<Config>, TempDir) {
    fallback_delegate_config_with_native_tools(primary_uri, backup_uri, agentic, None, None)
}

pub fn fallback_delegate_config_with_native_tools(
    primary_uri: String,
    backup_uri: String,
    agentic: bool,
    primary_native_tools: Option<bool>,
    backup_native_tools: Option<bool>,
) -> (Arc<Config>, TempDir) {
    use zeroclaw_config::autonomy::{DelegationMode, DelegationPolicy};
    use zeroclaw_config::schema::{
        AliasedAgentConfig, Config, CustomModelProviderConfig, ModelProviderConfig,
        RiskProfileConfig, RuntimeProfileConfig,
    };

    let temp_dir = TempDir::new().expect("temporary delegate fixture directory");
    let mut config = Config {
        data_dir: temp_dir.path().join("data"),
        config_path: temp_dir.path().join("config.toml"),
        ..Config::default()
    };
    config.reliability.provider_retries = 0;
    config.reliability.provider_backoff_ms = 1;
    config.providers.models.custom.insert(
        "primary".to_string(),
        CustomModelProviderConfig {
            base: ModelProviderConfig {
                uri: Some(primary_uri),
                model: Some("primary-model".to_string()),
                native_tools: primary_native_tools,
                fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                    "custom.backup",
                )],
                ..ModelProviderConfig::default()
            },
        },
    );
    config.providers.models.custom.insert(
        "backup".to_string(),
        CustomModelProviderConfig {
            base: ModelProviderConfig {
                uri: Some(backup_uri),
                // This deliberately matches the primary model. The two aliases
                // still represent distinct configured candidates.
                model: Some("primary-model".to_string()),
                native_tools: backup_native_tools,
                ..ModelProviderConfig::default()
            },
        },
    );
    config.risk_profiles.insert(
        "delegating".to_string(),
        RiskProfileConfig {
            delegation_policy: DelegationPolicy {
                mode: DelegationMode::Allow,
            },
            ..RiskProfileConfig::default()
        },
    );
    config.runtime_profiles.insert(
        "review".to_string(),
        RuntimeProfileConfig {
            agentic,
            ..RuntimeProfileConfig::default()
        },
    );
    for agent in ["caller", "target"] {
        config.agents.insert(
            agent.to_string(),
            AliasedAgentConfig {
                model_provider: "custom.primary".into(),
                risk_profile: "delegating".into(),
                runtime_profile: "review".into(),
                ..AliasedAgentConfig::default()
            },
        );
    }

    (Arc::new(config), temp_dir)
}

pub fn fallback_delegate_tool(config: Arc<Config>, workspace_dir: Option<PathBuf>) -> DelegateTool {
    let caller_policy =
        Arc::new(SecurityPolicy::for_agent(&config, "caller").expect("caller policy resolves"));
    let tool = DelegateTool::new(config.agents.clone(), None, caller_policy)
        .with_root_config(config.clone())
        .with_caller_alias("caller")
        .with_risk_profiles(config.risk_profiles.clone())
        .with_runtime_profiles(config.runtime_profiles.clone());

    match workspace_dir {
        Some(workspace_dir) => tool.with_workspace_dir(workspace_dir),
        None => tool,
    }
}

pub struct DelegateCostFixture {
    pub _tmp: TempDir,
    pub data_dir: PathBuf,
    pub config: Arc<Config>,
    pub tool: DelegateTool,
}

pub async fn goal_scope_for_delegate_fixture(
    fixture: &DelegateCostFixture,
) -> (
    crate::goal_accounting::GoalForegroundContext,
    Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting>,
    Arc<crate::cost::CostTracker>,
) {
    goal_scope_for_delegate_fixture_with_limit(fixture, None).await
}

pub async fn goal_scope_for_delegate_fixture_with_limit(
    fixture: &DelegateCostFixture,
    token_limit: Option<u64>,
) -> (
    crate::goal_accounting::GoalForegroundContext,
    Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting>,
    Arc<crate::cost::CostTracker>,
) {
    let rates = HashMap::from([
        ("delegate-cost-model.input".to_string(), 3.0),
        ("delegate-cost-model.output".to_string(), 15.0),
    ]);
    goal_scope_for_priced_delegate_with_limit(
        fixture,
        HashMap::from([("ollama.default".into(), rates)]),
        token_limit,
    )
    .await
}

pub async fn goal_scope_for_priced_delegate(
    fixture: &DelegateCostFixture,
    pricing: HashMap<String, HashMap<String, f64>>,
) -> (
    crate::goal_accounting::GoalForegroundContext,
    Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting>,
    Arc<crate::cost::CostTracker>,
) {
    goal_scope_for_priced_delegate_with_limit(fixture, pricing, None).await
}

pub async fn goal_scope_for_priced_delegate_with_limit(
    fixture: &DelegateCostFixture,
    pricing: HashMap<String, HashMap<String, f64>>,
    token_limit: Option<u64>,
) -> (
    crate::goal_accounting::GoalForegroundContext,
    Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting>,
    Arc<crate::cost::CostTracker>,
) {
    use zeroclaw_goal::accounting::GoalOperationAccountingFactory;
    let cp = ControlPlaneHandle::open(&fixture.data_dir).unwrap();
    let session = zeroclaw_goal::GoalSessionKey::zero_code("child-proof-session").unwrap();
    let scope = zeroclaw_goal::GoalExecutionScope::new("child-proof-goal", session.durable_id(), 1)
        .unwrap()
        .for_session(&session)
        .unwrap();
    let goal_store = cp.goal_store().unwrap();
    let task = TaskRecord {
        id: scope.task_id().into(),
        kind: TaskKind::Goal,
        agent: "caller".into(),
        status: TaskStatus::Running,
        owner_pid: std::process::id(),
        owner_boot_id: cp.boot_id.clone(),
        heartbeat_at: None,
        depth: 0,
        parent_id: None,
        originator_route: None,
        originator_chain: Vec::new(),
        delivered: false,
        idem_key: None,
        principal_id: None,
        session_id: Some(scope.session_id().into()),
        execution_epoch: 1,
        started_at: chrono::Utc::now().to_rfc3339(),
        finished_at: None,
    };
    let goal = zeroclaw_goal::GoalTaskRecord {
        task_id: task.id.clone(),
        objective: "child proof".into(),
        effective_token_limit: token_limit,
        ..Default::default()
    };
    assert_eq!(
        goal_store
            .create_or_replace_session_goal(task, goal)
            .await
            .unwrap(),
        zeroclaw_goal::GoalTransitionResult::Applied
    );
    let tracker = Arc::new(
        crate::cost::CostTracker::new(fixture.config.cost.clone(), &fixture.data_dir).unwrap(),
    );
    let pricer = Arc::new(crate::goal_accounting::ModelProviderGoalUsagePricer::new(
        Arc::new(pricing),
    ));
    let factory = crate::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
        goal_store,
        Arc::clone(&tracker),
        "caller",
        pricer,
    )
    .unwrap();
    let accountant = factory.for_scope(scope.clone());
    let root = crate::goal_accounting::GoalForegroundContext::new_root(
        scope,
        cp,
        CancellationToken::new(),
        Some(Instant::now() + Duration::from_secs(60)),
    );
    (root, accountant, tracker)
}

pub struct AdmissionCountingDelegateAccounting {
    pub inner: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting>,
    pub admits: Arc<std::sync::atomic::AtomicUsize>,
    pub settlements: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl zeroclaw_goal::accounting::GoalOperationAccounting for AdmissionCountingDelegateAccounting {
    fn admission_guard(&self) -> anyhow::Result<zeroclaw_goal::accounting::GoalOperationGuard> {
        self.inner.admission_guard()
    }

    async fn begin_dispatch(&self) -> anyhow::Result<zeroclaw_goal::task::GoalDispatchStart> {
        self.inner.begin_dispatch().await
    }

    fn mark_dispatch_entered(&self) {
        self.inner.mark_dispatch_entered();
    }

    fn set_abandonment_settlement(
        &self,
        settlement: zeroclaw_goal::accounting::GoalAbandonmentSettlement,
    ) {
        self.inner.set_abandonment_settlement(settlement);
    }

    async fn quiesce(&self) {
        self.inner.quiesce().await;
    }

    fn unsettled_failure(&self) -> Option<zeroclaw_goal::accounting::GoalAccountingFailure> {
        self.inner.unsettled_failure()
    }

    async fn release_unstarted(&self) -> anyhow::Result<()> {
        self.inner.release_unstarted().await
    }

    async fn admit(
        &self,
        request: zeroclaw_goal::accounting::GoalOperationRequest,
    ) -> anyhow::Result<()> {
        self.admits.fetch_add(1, Ordering::SeqCst);
        self.inner.admit(request).await
    }

    async fn settle(
        &self,
        settlement: zeroclaw_goal::accounting::GoalOperationSettlement,
    ) -> anyhow::Result<()> {
        self.settlements.fetch_add(1, Ordering::SeqCst);
        self.inner.settle(settlement).await
    }

    async fn pricing_complete(&self) -> anyhow::Result<bool> {
        self.inner.pricing_complete().await
    }
}

pub fn delegate_goal_ledger(data_dir: &Path) -> Vec<crate::cost::types::CostRecord> {
    let path = data_dir.join("state/costs.jsonl");
    if !path.exists() {
        return Vec::new();
    }
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

pub fn usage_completion(content: &str) -> serde_json::Value {
    serde_json::json!({
        "choices": [{
            "message": {"content": content}
        }],
        "usage": {"prompt_tokens": 1000, "completion_tokens": 200}
    })
}

/// Caller + agentic targets sharing one delegatable risk profile, with a
/// priced ollama-compat provider standing in at the HTTP boundary (the
/// same shape the peer-message cost-scope boundary test uses, where the
/// served provider ref demonstrably resolves the configured pricing).
pub async fn delegate_cost_fixture(
    mock_uri: String,
    daily_limit_usd: f64,
    cost_tracking_enabled: bool,
    target_ceiling_cents: u32,
) -> DelegateCostFixture {
    delegate_cost_fixture_opts(
        mock_uri,
        daily_limit_usd,
        cost_tracking_enabled,
        target_ceiling_cents,
        true,
    )
    .await
}

pub async fn delegate_cost_fixture_opts(
    mock_uri: String,
    daily_limit_usd: f64,
    cost_tracking_enabled: bool,
    target_ceiling_cents: u32,
    track_per_agent: bool,
) -> DelegateCostFixture {
    use zeroclaw_config::autonomy::{DelegationMode, DelegationPolicy};
    use zeroclaw_config::schema::{CostConfig, OllamaModelProviderConfig, RuntimeProfileConfig};

    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let workspace_dir = tmp.path().join("workspace");
    let mut root_config = Config {
        data_dir: data_dir.clone(),
        config_path: tmp.path().join("config.toml"),
        ..Config::default()
    };
    root_config.cost = CostConfig {
        enabled: cost_tracking_enabled,
        track_per_agent,
        daily_limit_usd,
        monthly_limit_usd: 10_000.0,
        ..CostConfig::default()
    };
    root_config.providers.models.ollama.insert(
        "default".to_string(),
        OllamaModelProviderConfig {
            base: ModelProviderConfig {
                model: Some("delegate-cost-model".to_string()),
                uri: Some(mock_uri),
                timeout_secs: Some(10),
                pricing: HashMap::from([
                    ("delegate-cost-model.input".to_string(), 3.0),
                    ("delegate-cost-model.output".to_string(), 15.0),
                ]),
                ..ModelProviderConfig::default()
            },
            ..OllamaModelProviderConfig::default()
        },
    );
    root_config.risk_profiles.insert(
        "delegate_cost_profile".to_string(),
        RiskProfileConfig {
            delegation_policy: DelegationPolicy {
                mode: DelegationMode::Allow,
            },
            // A bounded child denies tools that are not auto-approved, and
            // these tests need the between-call config tools to run.
            auto_approve: vec![
                "config_lowering_tool".to_string(),
                "config_mode_flip_tool".to_string(),
            ],
            ..RiskProfileConfig::default()
        },
    );
    root_config.runtime_profiles.insert(
        "delegate_cost_runtime".to_string(),
        RuntimeProfileConfig {
            agentic: true,
            max_tool_iterations: 5,
            max_cost_per_day_cents: target_ceiling_cents,
            ..RuntimeProfileConfig::default()
        },
    );
    let target_config = AliasedAgentConfig {
        model_provider: "ollama.default".into(),
        risk_profile: "delegate_cost_profile".into(),
        runtime_profile: "delegate_cost_runtime".into(),
        ..AliasedAgentConfig::default()
    };
    root_config
        .agents
        .insert("caller".to_string(), target_config.clone());
    root_config
        .agents
        .insert("target".to_string(), target_config.clone());
    root_config
        .agents
        .insert("target2".to_string(), target_config);

    let root_config = Arc::new(root_config);
    let caller_security = Arc::new(SecurityPolicy::for_agent(&root_config, "caller").unwrap());
    let tool = DelegateTool::new(root_config.agents.clone(), None, caller_security)
        .with_root_config(Arc::clone(&root_config))
        .with_workspace_dir(workspace_dir)
        .with_runtime(Arc::new(DelegateTestRuntime))
        .with_risk_profiles(root_config.risk_profiles.clone())
        .with_runtime_profiles(root_config.runtime_profiles.clone())
        .with_caller_alias("caller");

    DelegateCostFixture {
        _tmp: tmp,
        data_dir,
        config: root_config,
        tool,
    }
}
