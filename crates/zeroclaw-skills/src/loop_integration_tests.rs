//! Cross-subsystem turn-loop + skills review/creation integration tests relocated from `zeroclaw-kernel`.

use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use zeroclaw_api::ingress::TurnOrigin;
use zeroclaw_api::model_provider::{
    ChatMessage, ChatRequest, ChatResponse, ModelProvider, ProviderCapabilities, ToolCall,
};
use zeroclaw_config::schema::{
    AliasedAgentConfig, Config, ModelProviderConfig, OpenAIModelProviderConfig, RiskProfileConfig,
};
use zeroclaw_kernel::composition::test_support::{
    RecordingMemory, RecordingProviders, recording_capabilities,
};

struct ScriptedModelProvider {
    responses: Arc<Mutex<VecDeque<ChatResponse>>>,
    capabilities: ProviderCapabilities,
}

#[async_trait]
impl ModelProvider for ScriptedModelProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        self.capabilities.clone()
    }

    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        anyhow::bail!("chat_with_system should not be used in scripted model_provider tests");
    }

    async fn chat(
        &self,
        _request: ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<ChatResponse> {
        let mut responses = self
            .responses
            .lock()
            .expect("responses lock should be valid");
        responses
            .pop_front()
            .ok_or_else(|| anyhow::Error::msg("scripted model_provider exhausted responses"))
    }
}
impl ::zeroclaw_api::attribution::Attributable for ScriptedModelProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "ScriptedModelProvider"
    }
}

fn review_test_pricing() -> zeroclaw_kernel::agent::cost::ModelProviderPricing {
    use std::collections::HashMap;
    let mut model_pricing: HashMap<String, f64> = HashMap::new();
    model_pricing.insert("mock-model.input".to_string(), 3.0);
    model_pricing.insert("mock-model.output".to_string(), 15.0);
    let mut pricing: zeroclaw_kernel::agent::cost::ModelProviderPricing = HashMap::new();
    pricing.insert("mock-provider".to_string(), model_pricing);
    pricing.insert(
        "ollama.default".to_string(),
        pricing["mock-provider"].clone(),
    );
    pricing
}

fn review_test_history() -> Vec<ChatMessage> {
    // One completed tool call so `should_trigger` (threshold 1) fires.
    vec![
        ChatMessage::system("test"),
        ChatMessage::user("hello"),
        ChatMessage::assistant("..."),
        ChatMessage {
            role: "tool".to_string(),
            content: "ok".to_string(),
        },
    ]
}

async fn goal_child_continuation_fixture() -> (
    tempfile::TempDir,
    zeroclaw_kernel::goal_accounting::GoalForegroundContext,
    Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting>,
    Arc<zeroclaw_config::cost::CostTracker>,
) {
    use zeroclaw_goal::accounting::GoalOperationAccountingFactory;
    let directory = tempfile::TempDir::new().unwrap();
    let handle =
        zeroclaw_kernel::control_plane::ControlPlaneHandle::open(directory.path()).unwrap();
    let scope =
        zeroclaw_goal::GoalExecutionScope::new("continuation-goal", "continuation-session", 1)
            .unwrap();
    let task = zeroclaw_kernel::control_plane::TaskRecord {
        id: scope.task_id().into(),
        kind: zeroclaw_kernel::control_plane::TaskKind::Goal,
        agent: "main".into(),
        status: zeroclaw_kernel::control_plane::TaskStatus::Running,
        owner_pid: std::process::id(),
        owner_boot_id: handle.boot_id.clone(),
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
    let registry = handle.goal_store().unwrap();
    let goal = zeroclaw_goal::GoalTaskRecord {
        task_id: task.id.clone(),
        objective: "fixture".into(),
        ..Default::default()
    };
    assert_eq!(
        registry
            .create_or_replace_session_goal(task, goal)
            .await
            .unwrap(),
        zeroclaw_goal::GoalTransitionResult::Applied
    );
    let tracker = Arc::new(
        zeroclaw_config::cost::CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let pricer = Arc::new(
        zeroclaw_kernel::goal_accounting::ModelProviderGoalUsagePricer::new(Arc::new(
            review_test_pricing(),
        )),
    );
    let factory = zeroclaw_kernel::goal_accounting::RuntimeGoalOperationAccountingFactory::new(
        registry,
        Arc::clone(&tracker),
        "main",
        pricer,
    )
    .unwrap();
    let accountant = factory.for_scope(scope.clone());
    let root = zeroclaw_kernel::goal_accounting::GoalForegroundContext::new_root(
        scope,
        handle,
        tokio_util::sync::CancellationToken::new(),
        Some(tokio::time::Instant::now() + std::time::Duration::from_secs(60)),
    );
    (directory, root.child(), accountant, tracker)
}

fn goal_continuation_reply(text: &str) -> ChatResponse {
    ChatResponse {
        text: Some(text.into()),
        tool_calls: Vec::new(),
        usage: Some(zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(8),
            output_tokens: Some(3),
            cached_input_tokens: None,
            cache_creation_input_tokens: None,
            ..Default::default()
        }),
        reasoning_content: None,
    }
}

struct CancelAfterGoalSettlement {
    inner: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting>,
    count: std::sync::atomic::AtomicUsize,
    token: tokio_util::sync::CancellationToken,
}
#[async_trait]
impl zeroclaw_goal::accounting::GoalOperationAccounting for CancelAfterGoalSettlement {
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
        self.inner.admit(request).await
    }
    async fn settle(
        &self,
        settlement: zeroclaw_goal::accounting::GoalOperationSettlement,
    ) -> anyhow::Result<()> {
        let result = self.inner.settle(settlement).await;
        if self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            self.token.cancel();
        }
        result
    }
    async fn pricing_complete(&self) -> anyhow::Result<bool> {
        self.inner.pricing_complete().await
    }
}

fn assert_no_goal_run_context() {
    assert!(zeroclaw_kernel::goal_accounting::GoalForegroundContext::current().is_none());
    assert!(zeroclaw_api::tool::ToolExecutionContext::current().is_none());
    assert!(
        !zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .try_with(Option::is_some)
            .unwrap_or(false)
    );
}

struct SingleShotRunScopeAccounting {
    inner: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting>,
    child: zeroclaw_kernel::goal_accounting::GoalForegroundContext,
    accountant: std::sync::OnceLock<
        std::sync::Weak<dyn zeroclaw_goal::accounting::GoalOperationAccounting>,
    >,
    lifecycle: zeroclaw_kernel::live_config_authority::AgentLifecycleCoordinator,
    task_id: Option<tokio::task::Id>,
    calls: std::sync::atomic::AtomicUsize,
    admissions: std::sync::atomic::AtomicUsize,
}

impl SingleShotRunScopeAccounting {
    fn observe(&self) {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(tokio::task::try_id(), self.task_id);
        assert_eq!(self.lifecycle.active_turn_count("main"), 1);
        let active = zeroclaw_kernel::goal_accounting::GoalForegroundContext::current_for_child()
            .unwrap()
            .unwrap();
        let expected = self.child.scope_identity();
        assert_eq!(active.scope_identity().task_id(), expected.task_id());
        assert_eq!(active.scope_identity().session_id(), expected.session_id());
        assert_eq!(
            active.scope_identity().execution_epoch(),
            expected.execution_epoch()
        );
        assert_eq!(active.depth(), self.child.depth());
        assert_eq!(active.deadline(), self.child.deadline());
        assert_eq!(
            active.control_plane().boot_id,
            self.child.control_plane().boot_id
        );
        assert!(Arc::ptr_eq(
            &active.control_plane().store,
            &self.child.control_plane().store
        ));
        let expected_accountant = self.accountant.get().unwrap().upgrade().unwrap();
        let active_accountant = zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING
            .try_with(Clone::clone)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&active_accountant, &expected_accountant));
        let cancelled = self.child.token().is_cancelled();
        assert_eq!(active.token().is_cancelled(), cancelled);
        let api = zeroclaw_api::tool::ToolExecutionContext::current().unwrap();
        assert!(api.is_goal_foreground());
        assert_eq!(api.cancellation_token().unwrap().is_cancelled(), cancelled);
    }
}

#[async_trait]
impl zeroclaw_goal::accounting::GoalOperationAccounting for SingleShotRunScopeAccounting {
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
        self.observe();
        self.admissions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.admit(request).await
    }

    async fn settle(
        &self,
        settlement: zeroclaw_goal::accounting::GoalOperationSettlement,
    ) -> anyhow::Result<()> {
        self.observe();
        let result = self.inner.settle(settlement).await;
        self.observe();
        result
    }

    async fn pricing_complete(&self) -> anyhow::Result<bool> {
        self.observe();
        self.inner.pricing_complete().await
    }
}

#[derive(Clone, Copy)]
enum SingleShotSkillCase {
    ReflectionSuccess,
    ReviewSuccess,
    ReflectionFailure,
    NotTriggered,
    CancelAfterTurn,
}

async fn actual_goal_single_shot_skill_case(case: SingleShotSkillCase) {
    boxed_goal_single_shot_skill_case(case).await;
}

fn boxed_goal_single_shot_skill_case(
    case: SingleShotSkillCase,
) -> std::pin::Pin<Box<impl std::future::Future<Output = ()>>> {
    Box::pin(actual_goal_single_shot_skill_case_body(case))
}

fn single_shot_skill_config_and_authority(
    directory: &std::path::Path,
    workspace: std::path::PathBuf,
    provider_uri: String,
    case: SingleShotSkillCase,
) -> (
    Config,
    std::path::PathBuf,
    std::path::PathBuf,
    zeroclaw_kernel::live_config_authority::LiveConfigAuthority,
) {
    // Synchronous fixture setup returns before the real run is polled.
    // This does not guarantee compiler stack elimination.
    use zeroclaw_config::schema::{
        AliasedAgentConfig, ModelProviderConfig, OllamaModelProviderConfig, RiskProfileConfig,
    };

    let mut config = Config {
        data_dir: directory.join("runtime"),
        config_path: directory.join("config.toml"),
        ..Config::default()
    };
    config.memory.backend = "none".into();
    config.memory.auto_save = false;
    config.reliability.provider_retries = 0;
    config.providers.models.ollama.insert(
        "default".into(),
        OllamaModelProviderConfig {
            base: ModelProviderConfig {
                model: Some("mock-model".into()),
                uri: Some(provider_uri),
                native_tools: Some(matches!(case, SingleShotSkillCase::ReviewSuccess)),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    config.risk_profiles.insert(
        "fixture".into(),
        RiskProfileConfig {
            level: zeroclaw_config::autonomy::AutonomyLevel::Full,
            allowed_tools: vec!["file_read".into()],
            auto_approve: vec!["file_read".into()],
            ..Default::default()
        },
    );
    config.agents.insert(
        "main".into(),
        AliasedAgentConfig {
            model_provider: "ollama.default".into(),
            risk_profile: "fixture".into(),
            workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                path: Some(workspace),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    // Each success script supplies a reply for exactly one continuation,
    // regardless of which tool-call carrier the runtime recognizes.
    config.skills.skill_creation.enabled = !matches!(case, SingleShotSkillCase::ReviewSuccess);
    config.skills.skill_creation.reflection_enabled = config.skills.skill_creation.enabled;
    config.skills.skill_improvement.enabled =
        !matches!(case, SingleShotSkillCase::ReflectionSuccess);
    config.skills.skill_improvement.nudge_interval_iterations = 1;
    config.skills.skill_improvement.max_review_iterations = 2;
    let artifact_dir = config
        .agent_workspace_dir("main")
        .join("skills")
        .join("inspect-fixture-files");
    let runtime_dir = config.data_dir.clone();
    let authority =
        zeroclaw_kernel::live_config_authority::LiveConfigAuthority::for_tests(config.clone());
    (config, artifact_dir, runtime_dir, authority)
}

async fn actual_goal_single_shot_skill_case_body(case: SingleShotSkillCase) {
    crate::install_default_ports();
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };
    use zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING;

    let (directory, child, accountant, tracker) = goal_child_continuation_fixture().await;
    let server = MockServer::start().await;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = Arc::clone(&calls);
    let bodies = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let recorded = Arc::clone(&bodies);
    Mock::given(method("POST")).and(path("/v1/chat/completions"))
        .respond_with(move |request: &wiremock::Request| {
            let index = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            recorded.lock().unwrap().push(serde_json::from_slice(&request.body).unwrap());
            let usage = serde_json::json!({"prompt_tokens":8,"completion_tokens":3});
            let message = if matches!(case, SingleShotSkillCase::NotTriggered) {
                serde_json::json!({"role":"assistant","content":"single answer"})
            } else if index == 0 && matches!(case, SingleShotSkillCase::ReviewSuccess) {
                serde_json::json!({"role":"assistant","content":null,"tool_calls":[
                    {"id":"one","type":"function","function":{"name":"file_read","arguments":"{\"path\":\"one.txt\"}"}},
                    {"id":"two","type":"function","function":{"name":"file_read","arguments":"{\"path\":\"two.txt\"}"}}
                ]})
            } else if index == 0 {
                serde_json::json!({"role":"assistant","content":"<tool_call>{\"name\":\"file_read\",\"arguments\":{\"path\":\"one.txt\"}}</tool_call><tool_call>{\"name\":\"file_read\",\"arguments\":{\"path\":\"two.txt\"}}</tool_call>"})
            } else if index == 1 {
                serde_json::json!({"role":"assistant","content":"task complete"})
            } else if index == 2 {
                if matches!(case, SingleShotSkillCase::ReflectionFailure) {
                    return ResponseTemplate::new(400).set_body_json(serde_json::json!({"error":{"message":"fixture reflection failure"}}));
                }
                if matches!(case, SingleShotSkillCase::ReviewSuccess) {
                    serde_json::json!({"role":"assistant","content":"Nothing to save."})
                } else {
                    serde_json::json!({"role":"assistant","content":"---\nname: fixture\ndescription: Inspect fixture files.\n---\n\n# Inspect\n\nRead the files."})
                }
            } else {
                serde_json::json!({"role":"assistant","content":"Nothing to save."})
            };
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"choices":[{"message":message}],"usage":usage}))
        }).mount(&server).await;

    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("one.txt"), "first fixture").unwrap();
    std::fs::write(workspace.join("two.txt"), "second fixture").unwrap();
    let (config, artifact_dir, runtime_dir, authority) =
        single_shot_skill_config_and_authority(directory.path(), workspace, server.uri(), case);
    let lifecycle = authority.agent_lifecycle();
    let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
        if matches!(case, SingleShotSkillCase::CancelAfterTurn) {
            Arc::new(CancelAfterGoalSettlement {
                inner: accountant,
                count: std::sync::atomic::AtomicUsize::new(0),
                token: child.token().clone(),
            })
        } else {
            accountant
        };
    let observed = Arc::new(SingleShotRunScopeAccounting {
        inner: accountant,
        child: child.clone(),
        accountant: std::sync::OnceLock::new(),
        lifecycle: lifecycle.clone(),
        task_id: tokio::task::try_id(),
        calls: std::sync::atomic::AtomicUsize::new(0),
        admissions: std::sync::atomic::AtomicUsize::new(0),
    });
    let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> = observed.clone();
    assert!(observed.accountant.set(Arc::downgrade(&accountant)).is_ok());
    assert_no_goal_run_context();
    assert_eq!(lifecycle.active_turn_count("main"), 0);
    // Pin the unpolled run before by-value scopes so their carriers hold a handle.
    let run_future = Box::pin(zeroclaw_kernel::agent::loop_::run(
        config,
        "main",
        Some("Inspect fixture files".into()),
        None,
        None,
        None,
        Vec::new(),
        false,
        None,
        None,
        TurnOrigin::SubTurn,
        zeroclaw_kernel::agent::loop_::AgentRunOverrides {
            is_subagent: true,
            suppress_memory_inject: true,
            execution_capability: Some(authority.execution_capability()),
            ..Default::default()
        },
    ));
    // Construction must not start admission, accounting, provider or body work.
    assert_no_goal_run_context();
    assert_eq!(lifecycle.active_turn_count("main"), 0);
    assert_eq!(observed.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(bodies.lock().unwrap().is_empty());
    assert!(!runtime_dir.exists());
    assert!(!artifact_dir.exists());
    assert_eq!(
        tracker
            .get_strict_usage_totals_for_task_with_pricing("continuation-goal")
            .unwrap()
            .0,
        0
    );
    let result = GOAL_OPERATION_ACCOUNTING
        .scope(Some(accountant), child.scope(run_future))
        .await;
    assert_no_goal_run_context();
    assert_eq!(lifecycle.active_turn_count("main"), 0);
    let count = calls.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        observed
            .admissions
            .load(std::sync::atomic::Ordering::SeqCst),
        count
    );
    let goal = child
        .control_plane()
        .goal_store()
        .unwrap()
        .get_goal_task("continuation-goal")
        .await
        .unwrap()
        .unwrap();
    let tokens = tracker
        .get_strict_usage_totals_for_task_with_pricing("continuation-goal")
        .unwrap()
        .0;
    match case {
        SingleShotSkillCase::ReflectionSuccess => {
            assert_eq!(result.unwrap(), "task complete");
            assert_eq!(count, 3);
            assert_eq!(tokens, 33);
            assert!(artifact_dir.join("SKILL.md").exists());
            assert!(!artifact_dir.join("SKILL.toml").exists());
            assert_eq!(
                goal.accounting_state,
                zeroclaw_goal::GoalAccountingState::Complete
            );
            assert!(goal.pending_call_id.is_none());
            let requests = bodies.lock().unwrap();
            assert!(
                requests[1].to_string().contains("first fixture")
                    && requests[1].to_string().contains("second fixture")
            );
            assert!(requests[2].to_string().contains("Inspect fixture files"));
        }
        SingleShotSkillCase::ReviewSuccess => {
            assert_eq!(result.unwrap(), "task complete");
            assert_eq!(count, 3);
            assert_eq!(tokens, 33);
            assert!(!artifact_dir.exists());
            assert_eq!(
                goal.accounting_state,
                zeroclaw_goal::GoalAccountingState::Complete
            );
            assert!(goal.pending_call_id.is_none());
            let requests = bodies.lock().unwrap();
            assert!(
                requests[1].to_string().contains("first fixture")
                    && requests[1].to_string().contains("second fixture")
            );
            assert!(requests[2].to_string().contains("skill"));
        }
        SingleShotSkillCase::ReflectionFailure => {
            let error = result.unwrap_err();
            assert!(format!("{error:#}").contains("fixture reflection failure"));
            assert!(
                error
                    .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
                    .is_some()
            );
            assert_eq!(count, 3);
            assert_eq!(tokens, 22);
            assert!(
                !artifact_dir.join("SKILL.md").exists()
                    && !artifact_dir.join("SKILL.toml").exists()
            );
            assert_eq!(
                goal.accounting_state,
                zeroclaw_goal::GoalAccountingState::OutcomeUnknown
            );
            assert!(goal.pending_call_id.is_none());
        }
        SingleShotSkillCase::NotTriggered => {
            assert_eq!(result.unwrap(), "single answer");
            assert_eq!(count, 1);
            assert_eq!(tokens, 11);
            assert!(!artifact_dir.exists());
            assert_eq!(
                goal.accounting_state,
                zeroclaw_goal::GoalAccountingState::Complete
            );
            assert!(goal.pending_call_id.is_none());
        }
        SingleShotSkillCase::CancelAfterTurn => {
            let error = result.unwrap_err();
            assert!(
                error
                    .downcast_ref::<zeroclaw_kernel::agent::turn::ToolLoopCancelled>()
                    .is_some()
            );
            assert_eq!(count, 2);
            assert_eq!(tokens, 22);
            assert!(!artifact_dir.exists());
            assert_eq!(
                goal.accounting_state,
                zeroclaw_goal::GoalAccountingState::Complete
            );
            assert!(goal.pending_call_id.is_none());
        }
    }
}

#[tokio::test]
async fn goal_child_single_shot_prompt_mode_runs_enabled_reflection() {
    actual_goal_single_shot_skill_case(SingleShotSkillCase::ReflectionSuccess).await;
}
#[tokio::test]
async fn goal_child_single_shot_native_mode_runs_enabled_review() {
    actual_goal_single_shot_skill_case(SingleShotSkillCase::ReviewSuccess).await;
}
#[tokio::test]
async fn goal_child_single_shot_reflection_failure_stops_review_and_artifact() {
    actual_goal_single_shot_skill_case(SingleShotSkillCase::ReflectionFailure).await;
}
#[tokio::test]
async fn goal_child_single_shot_enabled_but_not_triggered_skips_continuations() {
    actual_goal_single_shot_skill_case(SingleShotSkillCase::NotTriggered).await;
}
#[tokio::test]
async fn goal_child_single_shot_cancellation_stops_optional_continuations() {
    actual_goal_single_shot_skill_case(SingleShotSkillCase::CancelAfterTurn).await;
}

#[tokio::test]
async fn goal_child_reflection_and_review_succeed_and_charge_same_accountant() {
    use zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING;
    let (directory, child, accountant, tracker) = goal_child_continuation_fixture().await;
    let provider = ScriptedModelProvider {
        responses: Arc::new(Mutex::new(VecDeque::from([
            goal_continuation_reply(
                "---\nname: fixture\ndescription: Fixture task.\n---\n\n# Fixture\n\nPerform the task.",
            ),
            goal_continuation_reply("Nothing to save."),
        ]))),
        capabilities: ProviderCapabilities::default(),
    };
    let creator = crate::creator::SkillCreator::new(
        directory.path().to_path_buf(),
        zeroclaw_config::schema::SkillCreationConfig {
            enabled: true,
            reflection_enabled: true,
            ..Default::default()
        },
    );
    let calls = vec![
        crate::creator::ToolCallRecord {
            name: "one".into(),
            args: serde_json::json!({}),
        },
        crate::creator::ToolCallRecord {
            name: "two".into(),
            args: serde_json::json!({}),
        },
    ];
    GOAL_OPERATION_ACCOUNTING
        .scope(
            Some(accountant),
            child.scope(async {
                let slug = creator
                    .create_from_execution_reflected(
                        "Fixture task",
                        &calls,
                        "done",
                        None,
                        "mock-provider",
                        &provider,
                        "mock-model",
                    )
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    directory
                        .path()
                        .join("skills")
                        .join(slug)
                        .join("SKILL.md")
                        .exists()
                );
                crate::review::try_run_skill_review(
                    None,
                    directory.path().to_path_buf(),
                    zeroclaw_config::schema::SkillImprovementConfig {
                        enabled: true,
                        cooldown_secs: 0,
                        nudge_interval_iterations: 1,
                        max_review_iterations: 2,
                    },
                    false,
                    review_test_history(),
                    Vec::new(),
                    &provider,
                    "mock-provider",
                    "mock-model",
                    None,
                    &zeroclaw_observability::observability::noop::NoopObserver,
                    &zeroclaw_config::schema::MultimodalConfig::default(),
                    &zeroclaw_config::schema::PacingConfig::default(),
                    0,
                    0,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
            }),
        )
        .await;
    assert_eq!(
        tracker
            .get_strict_usage_totals_for_task_with_pricing("continuation-goal")
            .unwrap()
            .0,
        22
    );
    assert!(provider.responses.lock().unwrap().is_empty());
}

#[tokio::test]
async fn goal_child_reflection_failure_preserves_provider_and_skips_fallback() {
    use zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING;
    let (directory, child, accountant, _tracker) = goal_child_continuation_fixture().await;
    let provider = ScriptedModelProvider {
        responses: Arc::default(),
        capabilities: ProviderCapabilities::default(),
    };
    let creator = crate::creator::SkillCreator::new(
        directory.path().to_path_buf(),
        zeroclaw_config::schema::SkillCreationConfig {
            enabled: true,
            reflection_enabled: true,
            ..Default::default()
        },
    );
    let calls = vec![
        crate::creator::ToolCallRecord {
            name: "one".into(),
            args: serde_json::json!({}),
        },
        crate::creator::ToolCallRecord {
            name: "two".into(),
            args: serde_json::json!({}),
        },
    ];
    let error = GOAL_OPERATION_ACCOUNTING
        .scope(
            Some(accountant),
            child.scope(async {
                creator
                    .create_from_execution_reflected(
                        "Fixture task",
                        &calls,
                        "done",
                        None,
                        "mock-provider",
                        &provider,
                        "mock-model",
                    )
                    .await
            }),
        )
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("scripted model_provider exhausted responses"));
    assert!(
        error
            .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
            .is_some()
    );
    assert!(
        !directory
            .path()
            .join("skills/fixture-task/SKILL.toml")
            .exists()
    );
    assert!(
        !directory
            .path()
            .join("skills/fixture-task/SKILL.md")
            .exists()
    );
}

#[tokio::test]
async fn goal_child_review_failure_retains_original_provider_error() {
    use zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING;
    let (directory, child, accountant, _tracker) = goal_child_continuation_fixture().await;
    let provider = ScriptedModelProvider {
        responses: Arc::default(),
        capabilities: ProviderCapabilities::default(),
    };
    let error = GOAL_OPERATION_ACCOUNTING
        .scope(
            Some(accountant),
            child.scope(async {
                crate::review::try_run_skill_review(
                    None,
                    directory.path().to_path_buf(),
                    zeroclaw_config::schema::SkillImprovementConfig {
                        enabled: true,
                        cooldown_secs: 0,
                        nudge_interval_iterations: 1,
                        max_review_iterations: 2,
                    },
                    false,
                    review_test_history(),
                    Vec::new(),
                    &provider,
                    "mock-provider",
                    "mock-model",
                    None,
                    &zeroclaw_observability::observability::noop::NoopObserver,
                    &zeroclaw_config::schema::MultimodalConfig::default(),
                    &zeroclaw_config::schema::PacingConfig::default(),
                    0,
                    0,
                    None,
                    None,
                    None,
                )
                .await
            }),
        )
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("scripted model_provider exhausted responses"));
    assert!(
        error
            .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
            .is_some()
    );
}

#[tokio::test]
async fn cancelled_goal_child_stops_before_optional_continuation() {
    use zeroclaw_goal::accounting::GOAL_OPERATION_ACCOUNTING;
    let (_directory, child, accountant, _tracker) = goal_child_continuation_fixture().await;
    child.token().cancel();
    let error = GOAL_OPERATION_ACCOUNTING
        .scope(
            Some(accountant),
            child.scope(async { zeroclaw_kernel::agent::loop_::check_goal_child_continuation() }),
        )
        .await
        .unwrap_err();
    assert!(
        error
            .downcast_ref::<zeroclaw_kernel::agent::turn::ToolLoopCancelled>()
            .is_some()
    );
}

#[tokio::test]
async fn skill_review_routes_vision_through_the_turns_binding() {
    use zeroclaw_kernel::composition::test_support::{
        IMAGE_TURN, VisionRouteProviders, capabilities_with_providers, counting_endpoint,
    };
    use zeroclaw_observability::observability::noop::NoopObserver;

    let principal =
        zeroclaw_api::principal::PrincipalId::for_oidc("https://issuer.example", "subject-sr");
    for refuse in [true, false] {
        let endpoint = counting_endpoint().await;
        let workspace = tempfile::TempDir::new().unwrap();
        let mut config = Config {
            data_dir: workspace.path().join("data"),
            config_path: workspace.path().join("config.toml"),
            ..Config::default()
        };
        config.providers.models.custom.insert(
            "vision".to_string(),
            zeroclaw_config::schema::CustomModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    uri: Some(endpoint.url.clone()),
                    model: Some("vision-model".to_string()),
                    api_key: Some("ambient-key".to_string()),
                    ..zeroclaw_config::schema::ModelProviderConfig::default()
                },
            },
        );
        config.multimodal.vision_model_provider = Some("custom.vision".to_string());
        let providers = Arc::new(if refuse {
            VisionRouteProviders::refusing()
        } else {
            VisionRouteProviders::default()
        });
        let bound = zeroclaw_kernel::composition::BoundCapabilities {
            capabilities: capabilities_with_providers(Arc::clone(&providers) as _),
            principal: Some(principal.clone()),
        };
        let model_provider = ScriptedModelProvider {
            responses: Arc::new(Mutex::new(VecDeque::from([ChatResponse {
                text: Some("Nothing to save.".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            }]))),
            capabilities: ProviderCapabilities::default(),
        };
        let mut history = review_test_history();
        history[1] = ChatMessage::user(IMAGE_TURN);
        let review_config = zeroclaw_config::schema::SkillImprovementConfig {
            enabled: true,
            cooldown_secs: 0,
            nudge_interval_iterations: 1,
            max_review_iterations: 2,
        };

        crate::review::maybe_run_skill_review(
            Some(&config),
            workspace.path().to_path_buf(),
            review_config,
            false,
            history,
            Vec::new(),
            &model_provider,
            "mock-provider",
            "mock-model",
            None,
            &NoopObserver,
            &config.multimodal,
            &zeroclaw_config::schema::PacingConfig::default(),
            0,
            0,
            None,
            Some("reviewed-agent"),
            Some(&bound),
        )
        .await;

        let vision = providers.vision.lock();
        assert!(
            !vision.is_empty(),
            "the review fork asks the turn's source for the vision route (refuse = {refuse})"
        );
        for request in vision.iter() {
            assert_eq!(request.provider_ref.as_deref(), Some("custom.vision"));
            assert_eq!(request.principal.as_ref(), Some(&principal));
        }
        assert_eq!(
            endpoint.connections(),
            0,
            "the configured vision route was contacted (refuse = {refuse})"
        );
    }
}

#[tokio::test]
async fn skill_review_fork_records_cost_usage_under_parent_scope() {
    use zeroclaw_kernel::agent::cost::{
        TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext,
    };
    use zeroclaw_observability::cost::CostTracker;
    use zeroclaw_observability::observability::noop::NoopObserver;

    // Fork's single provider turn returns "Nothing to save." with usage —
    // no tool calls, so the fork ends after one recorded provider call.
    let model_provider = ScriptedModelProvider {
        responses: Arc::new(Mutex::new(VecDeque::from([ChatResponse {
            text: Some("Nothing to save.".to_string()),
            tool_calls: Vec::new(),
            usage: Some(zeroclaw_providers::traits::TokenUsage {
                input_tokens: Some(800),
                output_tokens: Some(120),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                ..Default::default()
            }),
            reasoning_content: None,
        }]))),
        capabilities: ProviderCapabilities::default(),
    };
    let observer = NoopObserver;
    let workspace = tempfile::TempDir::new().unwrap();
    let cost_config = zeroclaw_config::schema::CostConfig {
        enabled: true,
        ..zeroclaw_config::schema::CostConfig::default()
    };
    let tracker = Arc::new(CostTracker::new(cost_config, workspace.path()).unwrap());
    let ctx =
        ToolLoopCostTrackingContext::new(Arc::clone(&tracker), Arc::new(review_test_pricing()));

    let review_config = zeroclaw_config::schema::SkillImprovementConfig {
        enabled: true,
        cooldown_secs: 0,
        nudge_interval_iterations: 1,
        max_review_iterations: 2,
    };

    TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(ctx),
            crate::review::maybe_run_skill_review(
                None,
                workspace.path().to_path_buf(),
                review_config,
                false,
                review_test_history(),
                Vec::new(),
                &model_provider,
                "mock-provider",
                "mock-model",
                None,
                &observer,
                &zeroclaw_config::schema::MultimodalConfig::default(),
                &zeroclaw_config::schema::PacingConfig::default(),
                0,
                0,
                None,
                None, // agent_alias — no parent alias in the review-fork test fixture,
                None,
            ),
        )
        .await;

    let summary = tracker.get_summary().unwrap();
    assert_eq!(
        summary.request_count, 1,
        "review fork must record its provider call under the parent cost scope"
    );
    assert_eq!(summary.total_tokens, 920);
    assert!(summary.session_cost_usd > 0.0);
}

#[tokio::test]
async fn skill_review_fork_respects_budget_under_parent_scope() {
    use zeroclaw_kernel::agent::cost::{
        TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext,
    };
    use zeroclaw_observability::cost::CostTracker;
    use zeroclaw_observability::observability::noop::NoopObserver;

    // Provider that WOULD record usage if reached — but the pre-exceeded
    // budget must block the call before it happens.
    let model_provider = ScriptedModelProvider {
        responses: Arc::new(Mutex::new(VecDeque::from([ChatResponse {
            text: Some("should not be reached".to_string()),
            tool_calls: Vec::new(),
            usage: Some(zeroclaw_providers::traits::TokenUsage {
                input_tokens: Some(800),
                output_tokens: Some(120),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                ..Default::default()
            }),
            reasoning_content: None,
        }]))),
        capabilities: ProviderCapabilities::default(),
    };
    let observer = NoopObserver;
    let workspace = tempfile::TempDir::new().unwrap();
    let cost_config = zeroclaw_config::schema::CostConfig {
        enabled: true,
        daily_limit_usd: 0.001, // very low limit
        ..zeroclaw_config::schema::CostConfig::default()
    };
    let tracker = Arc::new(CostTracker::new(cost_config, workspace.path()).unwrap());
    // Record usage that already exceeds the daily limit.
    tracker
        .record_usage(zeroclaw_observability::cost::types::TokenUsage::new(
            "mock-model",
            100_000,
            50_000,
            0,
            1.0,
            1.0,
            0.0,
        ))
        .unwrap();
    let before = tracker.get_summary().unwrap().request_count;

    let ctx =
        ToolLoopCostTrackingContext::new(Arc::clone(&tracker), Arc::new(review_test_pricing()));
    let review_config = zeroclaw_config::schema::SkillImprovementConfig {
        enabled: true,
        cooldown_secs: 0,
        nudge_interval_iterations: 1,
        max_review_iterations: 2,
    };

    TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(ctx),
            crate::review::maybe_run_skill_review(
                None,
                workspace.path().to_path_buf(),
                review_config,
                false,
                review_test_history(),
                Vec::new(),
                &model_provider,
                "mock-provider",
                "mock-model",
                None,
                &observer,
                &zeroclaw_config::schema::MultimodalConfig::default(),
                &zeroclaw_config::schema::PacingConfig::default(),
                0,
                0,
                None,
                None, // agent_alias — no parent alias in the review-fork test fixture,
                None,
            ),
        )
        .await;

    let after = tracker.get_summary().unwrap().request_count;
    assert_eq!(
        after, before,
        "budget-exceeded fork must not make a recorded provider call"
    );
}

/// Real-boundary regression: `maybe_run_skill_review` builds its own
/// fork history from the `history` argument and, after the fork's tool
/// loop returns, reads it back for the summary. The fork's tool loop can
/// trim that working history IN PLACE mid-fork (via the reported-token-
/// budget path in `turn/mod.rs::enforce_reported_budget`, which runs
/// right after a tool round is appended). A bulk seed history plus a
/// tiny `max_context_tokens` against a huge scripted reported-token
/// count forces exactly that: the fork's working history shrinks below
/// the length it had before the loop ran. Reaching the end of this
/// `.await` without panicking is the assertion — the old code captured
/// that pre-loop length and sliced the (now shorter) history with it,
/// which panics with a slice-out-of-range message.
#[tokio::test]
async fn skill_review_fork_survives_history_trim_without_panic() {
    use zeroclaw_observability::observability::noop::NoopObserver;

    // Three big user/assistant pairs plus one completed tool call (so
    // `should_trigger` at threshold 1 fires). The old code captured
    // `history.len()` == 8 here as `fork_start_len` before the fork's
    // loop ran.
    let big = "x".repeat(2000);
    let history = vec![
        ChatMessage::system("system"),
        ChatMessage::user(format!("turn1 {big}")),
        ChatMessage::assistant("a1".to_string()),
        ChatMessage::user(format!("turn2 {big}")),
        ChatMessage::assistant("a2".to_string()),
        ChatMessage::user(format!("turn3 {big}")),
        ChatMessage::assistant("a3".to_string()),
        ChatMessage {
            role: "tool".to_string(),
            content: "ok".to_string(),
        },
    ];

    // Turn 1: one native tool call against a real review tool, reporting
    // vastly more input tokens than the fork's configured budget so
    // `enforce_reported_budget` trims the fork's working history in
    // place right after the tool round lands. Turn 2: a plain
    // final-text response that ends the fork.
    let model_provider = ScriptedModelProvider {
        responses: Arc::new(Mutex::new(VecDeque::from([
            ChatResponse {
                text: None,
                tool_calls: vec![ToolCall {
                    id: "call-1".to_string(),
                    name: "skills_list".to_string(),
                    arguments: "{}".to_string(),
                    extra_content: None,
                }],
                usage: Some(zeroclaw_providers::traits::TokenUsage {
                    input_tokens: Some(1_000_000),
                    output_tokens: Some(10),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
            },
            ChatResponse {
                text: Some("Nothing to save.".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            },
        ]))),
        capabilities: ProviderCapabilities {
            native_tool_calling: true,
            ..ProviderCapabilities::default()
        },
    };

    let observer = NoopObserver;
    let workspace = tempfile::TempDir::new().unwrap();
    let review_config = zeroclaw_config::schema::SkillImprovementConfig {
        enabled: true,
        cooldown_secs: 0,
        nudge_interval_iterations: 1,
        max_review_iterations: 2,
    };

    crate::review::maybe_run_skill_review(
        None,
        workspace.path().to_path_buf(),
        review_config,
        false,
        history,
        Vec::new(),
        &model_provider,
        "mock-provider",
        "mock-model",
        None,
        &observer,
        &zeroclaw_config::schema::MultimodalConfig::default(),
        &zeroclaw_config::schema::PacingConfig::default(),
        0,
        // max_context_tokens: tiny against the scripted 1_000_000
        // reported input tokens, so the tool round trips the
        // reported-budget trim mid-fork.
        100,
        None,
        None, // agent_alias — no parent alias in the review-fork test fixture,
        None,
    )
    .await;
}

#[tokio::test]
async fn reflected_skill_creation_records_cost_usage_under_parent_scope() {
    use crate::creator::{SkillCreator, ToolCallRecord};
    use zeroclaw_kernel::agent::cost::{
        TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext,
    };
    use zeroclaw_observability::cost::CostTracker;

    // Reflection's single post-turn provider call returns a valid SKILL.md
    // with usage. It must go through `chat` (the scripted provider bails on
    // `chat_with_system`), and record its usage under the parent scope.
    let model_provider = ScriptedModelProvider {
        responses: Arc::new(Mutex::new(VecDeque::from([ChatResponse {
            text: Some(
                "---\nname: model-picked\ndescription: Build and test the project.\n---\n\n# X\n\nBody.\n"
                    .to_string(),
            ),
            tool_calls: Vec::new(),
            usage: Some(zeroclaw_providers::traits::TokenUsage {
                input_tokens: Some(800),
                output_tokens: Some(120),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                ..Default::default()
            }),
            reasoning_content: None,
        }]))),
        capabilities: ProviderCapabilities::default(),
    };

    let dir = tempfile::TempDir::new().unwrap();
    let creator = SkillCreator::new(
        dir.path().to_path_buf(),
        zeroclaw_config::schema::SkillCreationConfig {
            enabled: true,
            reflection_enabled: true,
            ..zeroclaw_config::schema::SkillCreationConfig::default()
        },
    );
    let tool_calls = vec![
        ToolCallRecord {
            name: "shell".to_string(),
            args: serde_json::json!({ "cmd": "build" }),
        },
        ToolCallRecord {
            name: "shell".to_string(),
            args: serde_json::json!({ "cmd": "test" }),
        },
    ];

    let workspace = tempfile::TempDir::new().unwrap();
    let cost_config = zeroclaw_config::schema::CostConfig {
        enabled: true,
        ..zeroclaw_config::schema::CostConfig::default()
    };
    let tracker = Arc::new(CostTracker::new(cost_config, workspace.path()).unwrap());
    let ctx =
        ToolLoopCostTrackingContext::new(Arc::clone(&tracker), Arc::new(review_test_pricing()));

    let slug = TOOL_LOOP_COST_TRACKING_CONTEXT
        .scope(
            Some(ctx),
            creator.create_from_execution_reflected(
                "Build and test the project",
                &tool_calls,
                "All tests passed.",
                None,
                "mock-provider",
                &model_provider,
                "mock-model",
            ),
        )
        .await
        .unwrap()
        .expect("a skill should be created from the reflected SKILL.md");
    assert_eq!(slug, "build-and-test-the-project");

    let summary = tracker.get_summary().unwrap();
    assert_eq!(
        summary.request_count, 1,
        "reflection must record its provider call under the parent cost scope"
    );
    assert_eq!(summary.total_tokens, 920);
    assert!(summary.session_cost_usd > 0.0);
}

struct SkillHookProvider {
    chats: Arc<std::sync::atomic::AtomicUsize>,
    native_calls: bool,
}

const SKILL_HOOK_REPLY: &str = "skill hook turn answered";

#[async_trait::async_trait]
impl zeroclaw_api::model_provider::ModelProvider for SkillHookProvider {
    fn capabilities(&self) -> zeroclaw_api::model_provider::ProviderCapabilities {
        zeroclaw_api::model_provider::ProviderCapabilities {
            native_tool_calling: self.native_calls,
            ..Default::default()
        }
    }

    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<String> {
        self.chats.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(SKILL_HOOK_REPLY.into())
    }

    async fn chat(
        &self,
        _request: zeroclaw_api::model_provider::ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> anyhow::Result<zeroclaw_api::model_provider::ChatResponse> {
        let call = self.chats.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (text, tool_calls) = match (call < 2, self.native_calls) {
            (false, _) => (Some(SKILL_HOOK_REPLY.to_string()), Vec::new()),
            (true, true) => (
                None,
                vec![zeroclaw_api::model_provider::ToolCall {
                    id: format!("probe-{call}"),
                    name: "skill_probe".into(),
                    arguments: format!(r#"{{"step":{call}}}"#),
                    extra_content: None,
                }],
            ),
            (true, false) => (
                Some(format!(
                    r#"<tool_call>{{"name":"skill_probe","arguments":{{"step":{call}}}}}</tool_call>"#
                )),
                Vec::new(),
            ),
        };
        Ok(zeroclaw_api::model_provider::ChatResponse {
            text,
            tool_calls,
            usage: None,
            reasoning_content: None,
        })
    }
}

impl zeroclaw_api::attribution::Attributable for SkillHookProvider {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Role::Provider(zeroclaw_api::attribution::ProviderKind::Model(
            zeroclaw_api::attribution::ModelProviderKind::Custom,
        ))
    }
    fn alias(&self) -> &str {
        "skill-hook"
    }
}

struct SkillHookProviders(Arc<std::sync::atomic::AtomicUsize>, bool);

impl zeroclaw_kernel::composition::ProviderSource for SkillHookProviders {
    fn model_provider(
        &self,
        _request: &zeroclaw_kernel::composition::ProviderRequest<'_>,
    ) -> anyhow::Result<Arc<dyn zeroclaw_api::model_provider::ModelProvider>> {
        Ok(Arc::new(SkillHookProvider {
            chats: Arc::clone(&self.0),
            native_calls: self.1,
        }))
    }
}

struct SkillProbeTool(Arc<std::sync::atomic::AtomicUsize>);

zeroclaw_api::mock_tool_attribution!(SkillProbeTool);

#[async_trait::async_trait]
impl zeroclaw_kernel::tools::Tool for SkillProbeTool {
    fn name(&self) -> &str {
        "skill_probe"
    }
    fn description(&self) -> &str {
        "Records that the turn executed a supplied tool."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(
        &self,
        _args: serde_json::Value,
    ) -> anyhow::Result<zeroclaw_api::tool::ToolResult> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(zeroclaw_api::tool::ToolResult {
            success: true,
            output: zeroclaw_api::tool::ToolOutput::default(),
            error: None,
        })
    }
}

/// Supplies `skill_probe`; `native` selects the native compatibility recipe
/// as well, so the same source covers both construction modes.
struct SkillProbeTools {
    executions: Arc<std::sync::atomic::AtomicUsize>,
    native: bool,
}

impl zeroclaw_kernel::composition::ToolSource for SkillProbeTools {
    fn native_recipe<'s>(
        &'s self,
        _request: &zeroclaw_kernel::composition::ToolRequest<'_>,
    ) -> anyhow::Result<Option<&'s zeroclaw_kernel::composition::NativeRegistryRecipe>> {
        Ok(self
            .native
            .then_some(&zeroclaw_kernel::composition::defaults::native_compat_registry))
    }

    fn tools(
        &self,
        _request: &zeroclaw_kernel::composition::ToolRequest<'_>,
    ) -> anyhow::Result<Vec<Box<dyn zeroclaw_kernel::tools::Tool>>> {
        Ok(vec![Box::new(SkillProbeTool(Arc::clone(&self.executions)))])
    }
}

fn skill_files(dir: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                skill_files(&path)
            } else {
                usize::from(matches!(
                    path.file_name().and_then(|name| name.to_str()),
                    Some("SKILL.toml" | "SKILL.md")
                ))
            }
        })
        .sum()
}

/// Runs one CLI turn that makes two supplied tool calls with skill creation
/// and skill review both enabled; `native` selects the native recipe and
/// `native_calls` native tool calls instead of XML ones. Returns (provider
/// chats, tool executions, generated skills visible to the selected agent).
async fn run_skill_hook_turn(native: bool, native_calls: bool) -> (usize, usize, usize) {
    crate::install_default_ports();
    let tmp = tempfile::TempDir::new().unwrap();
    let mut config = Config {
        data_dir: tmp.path().join("data"),
        config_path: tmp.path().join("config.toml"),
        ..Default::default()
    };
    config.memory.backend = "none".to_string();
    config.memory.auto_save = false;
    config.plugins.enabled = false;
    config.plugins.auto_discover = false;
    config.mcp.enabled = false;
    config.skills.skill_creation.enabled = true;
    config.skills.skill_creation.reflection_enabled = false;
    config.skills.skill_improvement.enabled = true;
    config.skills.skill_improvement.cooldown_secs = 0;
    config.skills.skill_improvement.nudge_interval_iterations = 1;
    config.risk_profiles.insert(
        "skill-hooks".to_string(),
        RiskProfileConfig {
            allowed_tools: vec!["skill_probe".into()],
            auto_approve: vec!["skill_probe".into()],
            ..Default::default()
        },
    );
    config.providers.models.openai.insert(
        "fast".to_string(),
        OpenAIModelProviderConfig {
            base: ModelProviderConfig {
                model: Some("gpt-4o-mini".to_string()),
                // Unroutable: only the supplied provider can answer.
                uri: Some("http://127.0.0.1:9".to_string()),
                ..Default::default()
            },
        },
    );
    config.agents.insert(
        "skill-agent".to_string(),
        AliasedAgentConfig {
            model_provider: "openai.fast".into(),
            risk_profile: "skill-hooks".into(),
            workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                path: Some(tmp.path().join("custom-workspace")),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let chats = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut capabilities = recording_capabilities(
        Arc::new(RecordingProviders::default()),
        Arc::new(RecordingMemory::default()),
        Arc::new(SkillProbeTools {
            executions: Arc::clone(&executions),
            native,
        }),
    );
    capabilities.providers = Arc::new(SkillHookProviders(Arc::clone(&chats), native_calls));

    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        zeroclaw_kernel::agent::loop_::run_with_capabilities(
            config.clone(),
            capabilities,
            None,
            "skill-agent",
            Some("probe the supplied tool twice".to_owned()),
            None,
            None,
            None,
            Vec::new(),
            false,
            None,
            None,
            TurnOrigin::Interactive,
            zeroclaw_kernel::agent::loop_::AgentRunOverrides::default(),
        ),
    )
    .await
    .expect("bounded skill hook turn")
    .expect("the supplied provider serves the turn");
    assert_eq!(reply, SKILL_HOOK_REPLY);
    assert_eq!(skill_files(&config.data_dir.join("skills")), 0);
    (
        chats.load(std::sync::atomic::Ordering::SeqCst),
        executions.load(std::sync::atomic::Ordering::SeqCst),
        crate::load_skills_for_agent_from_config(&config, "skill-agent")
            .iter()
            .filter(|skill| skill.name == "probe-the-supplied-tool-twice")
            .count(),
    )
}

/// A supplied-only CLI turn runs no native skill work after it answers:
/// no skill is written and no review asks the provider again, whichever
/// way the model calls tools.
#[tokio::test]
async fn run_supplied_only_turn_skips_post_turn_skill_creation_and_review() {
    for native_calls in [false, true] {
        let (chats, executions, skills) = run_skill_hook_turn(false, native_calls).await;
        assert_eq!(
            executions, 2,
            "native_calls={native_calls}: both tool calls ran"
        );
        assert_eq!(chats, 3, "native_calls={native_calls}: no review call");
        assert_eq!(skills, 0, "native_calls={native_calls}: no skill written");
    }
}

/// Both call formats create a workspace skill with the native recipe.
/// The native tool messages also trigger the post-turn review.
#[tokio::test]
async fn run_native_compat_turn_keeps_post_turn_skill_creation_and_review() {
    let (_, executions, skills) = run_skill_hook_turn(true, false).await;
    assert_eq!(executions, 2, "the XML turn made both supplied tool calls");
    assert_eq!(skills, 1, "skill creation wrote one skill");
    let (chats, executions, skills) = run_skill_hook_turn(true, true).await;
    assert_eq!(skills, 1, "the native turn wrote one workspace skill");
    assert_eq!(
        executions, 2,
        "the native turn made both supplied tool calls"
    );
    assert!(
        chats > 3,
        "the skill review asked the provider again: {chats}"
    );
}
