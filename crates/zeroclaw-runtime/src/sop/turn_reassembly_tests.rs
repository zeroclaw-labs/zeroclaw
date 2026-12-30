//! Cross-subsystem live SOP turn-driver tests relocated from `zeroclaw-kernel`.

use crate::agent::TurnEvent;
use crate::agent::turn::*;
use crate::observability::NoopObserver;

use anyhow::Result;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use zeroclaw_api::model_provider::{ChatMessage, ChatResponse, ModelProvider, ToolCall};

struct BudgetFencedSopAccounting;

#[async_trait::async_trait]
impl zeroclaw_goal::accounting::GoalOperationAccounting for BudgetFencedSopAccounting {
    async fn admit(&self, _: zeroclaw_goal::accounting::GoalOperationRequest) -> Result<()> {
        Err(zeroclaw_goal::accounting::GoalBudgetExhausted::default().into())
    }
    fn admission_guard(&self) -> Result<zeroclaw_goal::accounting::GoalOperationGuard> {
        panic!("budget-fenced SOP call has no admitted operation")
    }
    async fn begin_dispatch(&self) -> Result<zeroclaw_goal::task::GoalDispatchStart> {
        panic!("budget-fenced SOP call must not enter dispatch")
    }
    async fn settle(&self, _: zeroclaw_goal::accounting::GoalOperationSettlement) -> Result<()> {
        panic!("refused live SOP call has no attempt to settle")
    }
    async fn release_unstarted(&self) -> Result<()> {
        panic!("budget-fenced SOP call never admitted")
    }
    async fn pricing_complete(&self) -> Result<bool> {
        Ok(true)
    }
}

struct CountingSopAccounting {
    admissions: Arc<std::sync::atomic::AtomicUsize>,
    settlements: Arc<std::sync::atomic::AtomicUsize>,
    dispatch_gate: Arc<tokio::sync::Mutex<()>>,
    dispatches: AtomicUsize,
    expected_incomplete: Option<zeroclaw_goal::GoalAccountingState>,
    observed: Arc<std::sync::Mutex<Vec<zeroclaw_goal::accounting::GoalOperationSettlement>>>,
}

#[async_trait::async_trait]
impl zeroclaw_goal::accounting::GoalOperationAccounting for CountingSopAccounting {
    async fn admit(&self, _: zeroclaw_goal::accounting::GoalOperationRequest) -> Result<()> {
        self.admissions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    fn admission_guard(&self) -> Result<zeroclaw_goal::accounting::GoalOperationGuard> {
        assert_eq!(self.admissions.load(Ordering::SeqCst), 1);
        Ok(zeroclaw_goal::accounting::GoalOperationGuard::new(()))
    }
    async fn begin_dispatch(&self) -> Result<zeroclaw_goal::task::GoalDispatchStart> {
        let gate = Arc::clone(&self.dispatch_gate).lock_owned().await;
        Ok(zeroclaw_goal::task::GoalDispatchStart::new(gate))
    }
    fn mark_dispatch_entered(&self) {
        assert!(self.dispatch_gate.try_lock().is_err());
        assert_eq!(self.dispatches.fetch_add(1, Ordering::SeqCst), 0);
    }
    async fn settle(
        &self,
        settlement: zeroclaw_goal::accounting::GoalOperationSettlement,
    ) -> Result<()> {
        assert_eq!(self.dispatches.load(Ordering::SeqCst), 1);
        assert!(self.dispatch_gate.try_lock().is_ok());
        self.settlements
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.observed.lock().unwrap().push(settlement.clone());
        if let Some(expected) = self.expected_incomplete {
            assert_eq!(settlement.accounting_state, expected);
            return Err(zeroclaw_goal::accounting::GoalAccountingFailure::settled(
                settlement.accounting_state,
                &["incomplete provider usage".into()],
            )
            .into());
        }
        Ok(())
    }
    async fn release_unstarted(&self) -> Result<()> {
        panic!("this SOP fixture must settle its entered dispatch")
    }
    async fn pricing_complete(&self) -> Result<bool> {
        Ok(true)
    }
}

fn start_sop_error_http_fixture(
    mode: &'static str,
    requests: Arc<std::sync::atomic::AtomicUsize>,
) -> (
    String,
    tokio::sync::oneshot::Sender<()>,
    std::thread::JoinHandle<()>,
) {
    let (address_tx, address_rx) = std::sync::mpsc::sync_channel(1);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let handler = move || {
                let requests = Arc::clone(&requests);
                async move {
                    requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if mode == "malformed-http" {
                        (axum::http::StatusCode::OK, axum::Json(serde_json::json!({
                            "choices": [{"message": {"content": "response"}}],
                            "usage": {"prompt_tokens": "invalid", "completion_tokens": 3}
                        })))
                    } else if mode == "valid-http" {
                        (axum::http::StatusCode::OK, axum::Json(serde_json::json!({
                            "choices": [{"message": {"content": "response"}}],
                            "usage": {"prompt_tokens": 8, "completion_tokens": 3, "prompt_tokens_details": null}
                        })))
                    } else {
                        (axum::http::StatusCode::BAD_REQUEST, axum::Json(serde_json::json!({
                            "error": {"message": "synthetic SOP HTTP failure"}
                        })))
                    }
                }
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            address_tx.send(format!("http://{}", listener.local_addr().unwrap())).unwrap();
            let app = axum::Router::new().route("/chat/completions", axum::routing::post(handler));
            axum::serve(listener, app).with_graceful_shutdown(async { let _ = stop_rx.await; }).await.unwrap();
        });
    });
    (address_rx.recv().unwrap(), stop_tx, thread)
}

struct FailingSopProvider(Arc<std::sync::atomic::AtomicUsize>);

impl zeroclaw_api::attribution::Attributable for FailingSopProvider {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Role::Provider(zeroclaw_api::attribution::ProviderKind::Model(
            zeroclaw_api::attribution::ModelProviderKind::Custom,
        ))
    }
    fn alias(&self) -> &str {
        "FailingSopProvider"
    }
}

#[async_trait::async_trait]
impl ModelProvider for FailingSopProvider {
    async fn chat_with_system(
        &self,
        _: Option<&str>,
        _: &str,
        _: &str,
        _: Option<f64>,
    ) -> Result<String> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        anyhow::bail!("synthetic provider failure after dispatch")
    }
}

// Test-only dispatch bypass: unlike ProviderDispatch, this deliberately
// returns a string without producing a physical-attempt report.
struct UninstrumentedSopAdapter;

impl crate::sop::capability::LlmGenerateAdapter for UninstrumentedSopAdapter {
    fn generate(&self, _: Option<&str>, _: &str) -> std::result::Result<String, String> {
        Ok("unused ordinary result".into())
    }

    fn generate_goal_accounted(&self, _: Option<&str>, _: &str) -> Option<Result<String>> {
        use crate::tools::model_call_gate::{
            GoalModelCallPrecheck, goal_model_call_precheck, run_goal_model_call,
        };
        use zeroclaw_tools::model_call::ToolModelCallOutcome;

        let ticket = match goal_model_call_precheck() {
            GoalModelCallPrecheck::Admissible(ticket) => *ticket,
            GoalModelCallPrecheck::Refused(error) => return Some(Err(error)),
            GoalModelCallPrecheck::Ordinary => panic!("expected Goal scope"),
        };
        Some(
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                match runtime.block_on(run_goal_model_call(
                    ticket,
                    "test.default",
                    "test-model",
                    None,
                    Box::pin(async { Ok("unaccounted".to_owned()) }),
                )) {
                    ToolModelCallOutcome::Completed(result) => result,
                    ToolModelCallOutcome::Refused(error)
                    | ToolModelCallOutcome::Stopped { stop: error, .. } => Err(error),
                }
            })
            .join()
            .expect("test bridge thread must finish"),
        )
    }
}

#[tokio::test]
async fn goal_live_sop_llm_generate_budget_stop_settles_current_and_queue() {
    use crate::agent::cost::{TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext};
    use crate::sop::capability::{
        LlmGenerateCapability, ProviderLlmAdapter, SopCapabilityRegistry,
    };
    use crate::sop::step_contract::StepFailure;
    use crate::sop::types::{
        Sop, SopEvent, SopExecutionMode, SopPriority, SopRunAction, SopRunStatus, SopStep,
        SopStepKind, SopTrigger, SopTriggerSource,
    };
    use zeroclaw_goal::accounting::{
        GOAL_OPERATION_ACCOUNTING, GoalBudgetExhausted, GoalOrdinarySpendRefusal,
    };

    for failure_policy in [StepFailure::Retry { max: 2 }, StepFailure::Goto { step: 2 }] {
        for terminal_write_failure in [false, true] {
            for refusal_cause in [
                "budget",
                "goal-budget",
                "no-accountant",
                "no-foreground",
                "cancelled",
                "deadline",
                "no-attempt",
                "missing",
                "provider-error",
                "malformed-http",
                "http-error",
                "valid-http",
            ] {
                if terminal_write_failure && refusal_cause == "valid-http" {
                    continue;
                }
                let directory = tempfile::tempdir().unwrap();
                let tracker = Arc::new(
                    crate::cost::CostTracker::new(
                        zeroclaw_config::schema::CostConfig {
                            enabled: true,
                            daily_limit_usd: 1.0,
                            monthly_limit_usd: 100.0,
                            ..Default::default()
                        },
                        directory.path(),
                    )
                    .unwrap(),
                );
                if refusal_cause == "budget" {
                    tracker
                        .record_usage(crate::cost::types::TokenUsage::new(
                            "test/model",
                            1_000_000,
                            0,
                            0,
                            2.0,
                            0.0,
                            0.0,
                        ))
                        .unwrap();
                }
                let cost = ToolLoopCostTrackingContext::new(
                    tracker,
                    Arc::new(crate::agent::cost::ModelProviderPricing::new()),
                );
                let parent_requests = Arc::new(std::sync::Mutex::new(Vec::new()));
                let provider = Arc::new(CaptureProvider {
                    requests: Arc::clone(&parent_requests),
                    metered_text: false,
                });
                let provider_errors = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let http_fixture = matches!(
                    refusal_cause,
                    "malformed-http" | "http-error" | "valid-http"
                )
                .then(|| start_sop_error_http_fixture(refusal_cause, Arc::clone(&provider_errors)));
                let adapter: Arc<dyn crate::sop::capability::LlmGenerateAdapter> =
                    if refusal_cause == "no-attempt" {
                        Arc::new(UninstrumentedSopAdapter)
                    } else if let Some((address, _, _)) = &http_fixture {
                        let provider =
                            zeroclaw_providers::openai::OpenAiModelProvider::builder("fixture")
                                .base_url(address)
                                .credential(Some("synthetic-key"))
                                .build();
                        Arc::new(ProviderLlmAdapter::with_route(
                            Arc::new(provider),
                            "openai.fixture".into(),
                            "test-model".into(),
                        ))
                    } else if refusal_cause == "provider-error" {
                        Arc::new(ProviderLlmAdapter::with_route(
                            Arc::new(FailingSopProvider(Arc::clone(&provider_errors))),
                            "test.default".into(),
                            "test-model".into(),
                        ))
                    } else {
                        Arc::new(ProviderLlmAdapter::with_route(
                            provider.clone(),
                            "test.default".into(),
                            "test-model".into(),
                        ))
                    };
                let mut registry = SopCapabilityRegistry::with_builtins();
                registry.register(LlmGenerateCapability::new(Some(adapter)));
                let sop = Sop {
                    name: "goal-llm-budget".into(),
                    description: "budget refusal".into(),
                    version: "1.0.0".into(),
                    priority: SopPriority::Normal,
                    execution_mode: SopExecutionMode::Deterministic,
                    triggers: vec![SopTrigger::Manual],
                    steps: vec![
                        SopStep {
                            number: 1,
                            title: "model".into(),
                            kind: SopStepKind::Capability,
                            capability: Some("llm.generate".into()),
                            capability_input: Some(serde_json::json!({"instruction":"summarize"})),
                            on_failure: failure_policy.clone(),
                            ..SopStep::default()
                        },
                        SopStep {
                            number: 2,
                            title: "must not run".into(),
                            kind: SopStepKind::Capability,
                            capability: Some("noop".into()),
                            ..SopStep::default()
                        },
                    ],
                    cooldown_secs: 0,
                    max_concurrent: 1,
                    location: None,
                    deterministic: true,
                    admission_policy: Default::default(),
                    max_pending_approvals: 0,
                    agent: None,
                    decision: None,
                };
                let mut engine = crate::sop::SopEngine::new(Default::default())
                    .with_capabilities(Arc::new(registry));
                if terminal_write_failure {
                    engine = engine.with_store(Arc::new(
                        crate::sop::engine::tests::FailFirstFinishStore::new(),
                    ));
                }
                engine.set_sops_for_test(vec![sop]);
                let action = engine
                    .start_run(
                        "goal-llm-budget",
                        SopEvent {
                            source: SopTriggerSource::Manual,
                            topic: None,
                            payload: None,
                            timestamp: "2026-07-16T00:00:00Z".into(),
                        },
                    )
                    .unwrap();
                let run_id = match &action {
                    SopRunAction::DeterministicStep { run_id, .. } => run_id.clone(),
                    other => panic!("expected deterministic step, got {other:?}"),
                };
                let engine = Arc::new(std::sync::Mutex::new(engine));
                let (later_engine, later_id, later_action) =
                    start_single_step_with_capability(None, None);
                let mut queued: Vec<crate::ports::sop::BoxedLiveSopAction> =
                    vec![Box::new(crate::sop::executor::QueuedSopAction {
                        engine: Arc::clone(&engine),
                        audit: None,
                        action,
                    })];
                if refusal_cause != "valid-http" {
                    queued.push(Box::new(crate::sop::executor::QueuedSopAction {
                        engine: Arc::clone(&later_engine),
                        audit: None,
                        action: later_action,
                    }));
                }
                let control_plane =
                    crate::control_plane::ControlPlaneHandle::open(directory.path()).unwrap();
                let deadline = if refusal_cause == "deadline" {
                    tokio::time::Instant::now() - Duration::from_secs(1)
                } else {
                    tokio::time::Instant::now() + Duration::from_secs(60)
                };
                let root = crate::goal_accounting::GoalForegroundContext::new_root(
                    zeroclaw_goal::GoalExecutionScope::new("goal-sop", "matrix_goal-sop", 1)
                        .unwrap(),
                    control_plane,
                    CancellationToken::new(),
                    Some(deadline),
                );
                if refusal_cause == "cancelled" {
                    root.token().cancel();
                }
                let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
                let mut history = vec![ChatMessage::user("parent prefix")];
                let mut crumb = false;
                let mut cache = std::collections::HashMap::new();
                let multimodal = zeroclaw_config::schema::MultimodalConfig::default();
                let pacing = zeroclaw_config::schema::PacingConfig::default();
                let knobs = LoopKnobs::default();
                let transport = zeroclaw_api::ingress::Transport::Channel {
                    kind: "matrix".into(),
                    alias: "matrix".into(),
                };
                let drive = TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                    Some(cost),
                    drive_live_sop_actions(
                        queued,
                        &mut history,
                        &mut crumb,
                        &*provider,
                        "capture",
                        "capture-model",
                        "capture-model",
                        None,
                        &tools,
                        &NoopObserver,
                        true,
                        false,
                        None,
                        None,
                        &multimodal,
                        None,
                        5,
                        None,
                        &[],
                        &[],
                        None,
                        None,
                        &pacing,
                        false,
                        false,
                        30_000,
                        zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(100_000),
                        None,
                        &knobs,
                        "matrix",
                        None,
                        &transport,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some("main"),
                        None,
                        None,
                        None,
                        &mut cache,
                    ),
                );
                let admissions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let settlements = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
                let accountant: Arc<dyn zeroclaw_goal::accounting::GoalOperationAccounting> =
                    if refusal_cause == "goal-budget" {
                        Arc::new(BudgetFencedSopAccounting)
                    } else if matches!(
                        refusal_cause,
                        "no-attempt"
                            | "missing"
                            | "provider-error"
                            | "malformed-http"
                            | "http-error"
                            | "valid-http"
                    ) {
                        Arc::new(CountingSopAccounting {
                            admissions: Arc::clone(&admissions),
                            settlements: Arc::clone(&settlements),
                            dispatch_gate: Arc::new(tokio::sync::Mutex::new(())),
                            dispatches: AtomicUsize::new(0),
                            expected_incomplete: match refusal_cause {
                                "missing" | "http-error" => {
                                    Some(zeroclaw_goal::GoalAccountingState::Missing)
                                }
                                "provider-error" => {
                                    Some(zeroclaw_goal::GoalAccountingState::OutcomeUnknown)
                                }
                                "malformed-http" => {
                                    Some(zeroclaw_goal::GoalAccountingState::Invalid)
                                }
                                _ => None,
                            },
                            observed: Arc::clone(&observed),
                        })
                    } else {
                        Arc::new(RefusedSopAccounting)
                    };
                let result = match refusal_cause {
                    "no-accountant" => root.scope(drive).await,
                    "no-foreground" => {
                        GOAL_OPERATION_ACCOUNTING
                            .scope(Some(accountant), drive)
                            .await
                    }
                    _ => {
                        GOAL_OPERATION_ACCOUNTING
                            .scope(Some(accountant), root.scope(drive))
                            .await
                    }
                };
                if let Some((_, stop, thread)) = http_fixture {
                    stop.send(()).unwrap();
                    thread.join().unwrap();
                }
                if refusal_cause == "valid-http" {
                    result.unwrap();
                    assert_eq!(provider_errors.load(std::sync::atomic::Ordering::SeqCst), 1);
                    assert_eq!(admissions.load(std::sync::atomic::Ordering::SeqCst), 1);
                    assert_eq!(settlements.load(std::sync::atomic::Ordering::SeqCst), 1);
                    let recorded = observed.lock().unwrap();
                    assert_eq!(
                        recorded[0].accounting_state,
                        zeroclaw_goal::GoalAccountingState::Complete
                    );
                    assert_eq!(recorded[0].events.len(), 1);
                    assert_eq!(
                        (
                            recorded[0].events[0].usage.input_tokens,
                            recorded[0].events[0].usage.output_tokens
                        ),
                        (Some(8), Some(3))
                    );
                    drop(recorded);
                    let guard = engine.lock().unwrap();
                    let run = guard.get_run(&run_id).unwrap();
                    assert_eq!(run.status, SopRunStatus::Completed);
                    assert_eq!(run.step_results.len(), 2);
                    assert!(run.step_results[0].output.contains("response"));
                    assert_eq!(
                        run.step_results[0].status,
                        crate::sop::types::SopStepStatus::Completed
                    );
                    continue;
                }
                let error = result.unwrap_err();
                assert!(error.is::<zeroclaw_api::tool::GoalChildOperationError>());
                if matches!(refusal_cause, "cancelled" | "deadline") {
                    assert!(error.is::<zeroclaw_api::tool::ToolExecutionCancelled>());
                    assert!(!error.is::<GoalOrdinarySpendRefusal>());
                } else if refusal_cause == "budget" {
                    let refusal = error
                        .downcast_ref::<GoalOrdinarySpendRefusal>()
                        .expect("ordinary budget refusal survives");
                    assert_eq!(refusal.clean_tool_phase(), !terminal_write_failure);
                } else if refusal_cause == "goal-budget" {
                    assert!(error.chain().any(|cause| cause.is::<GoalBudgetExhausted>()));
                    if terminal_write_failure {
                        assert!(
                            !error
                                .downcast_ref::<GoalOrdinarySpendRefusal>()
                                .unwrap()
                                .clean_tool_phase()
                        );
                    }
                } else if refusal_cause == "no-attempt" {
                    assert!(format!("{error:#}").contains("no accounted provider attempt"));
                    assert_eq!(admissions.load(std::sync::atomic::Ordering::SeqCst), 1);
                    assert_eq!(settlements.load(std::sync::atomic::Ordering::SeqCst), 1);
                } else if refusal_cause == "missing" {
                    let accounting = error
                        .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
                        .expect("missing usage must remain a typed Goal accounting failure");
                    assert_eq!(
                        accounting.accounting_state(),
                        zeroclaw_goal::GoalAccountingState::Missing
                    );
                    assert_eq!(admissions.load(std::sync::atomic::Ordering::SeqCst), 1);
                    assert_eq!(settlements.load(std::sync::atomic::Ordering::SeqCst), 1);
                } else if refusal_cause == "provider-error" {
                    let accounting = error
                        .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
                        .expect("unknown usage must remain a typed Goal accounting failure");
                    assert_eq!(
                        accounting.accounting_state(),
                        zeroclaw_goal::GoalAccountingState::OutcomeUnknown
                    );
                    assert!(
                        format!("{error:#}").contains("synthetic provider failure after dispatch")
                    );
                    assert_eq!(provider_errors.load(std::sync::atomic::Ordering::SeqCst), 1);
                    assert_eq!(admissions.load(std::sync::atomic::Ordering::SeqCst), 1);
                    assert_eq!(settlements.load(std::sync::atomic::Ordering::SeqCst), 1);
                } else if matches!(refusal_cause, "malformed-http" | "http-error") {
                    let accounting = error
                        .downcast_ref::<zeroclaw_goal::accounting::GoalAccountingFailure>()
                        .expect("incomplete usage must remain a typed Goal accounting failure");
                    let expected = if refusal_cause == "malformed-http" {
                        zeroclaw_goal::GoalAccountingState::Invalid
                    } else {
                        zeroclaw_goal::GoalAccountingState::Missing
                    };
                    assert_eq!(accounting.accounting_state(), expected);
                    if refusal_cause == "http-error" {
                        assert!(format!("{error:#}").contains("synthetic SOP HTTP failure"));
                    } else {
                        let observed = observed.lock().unwrap();
                        assert_eq!(
                            observed[0]
                                .events
                                .iter()
                                .filter_map(|event| event.usage.output_tokens)
                                .sum::<u64>(),
                            3
                        );
                    }
                    assert_eq!(provider_errors.load(std::sync::atomic::Ordering::SeqCst), 1);
                    assert_eq!(admissions.load(std::sync::atomic::Ordering::SeqCst), 1);
                    assert_eq!(settlements.load(std::sync::atomic::Ordering::SeqCst), 1);
                } else {
                    assert!(
                        format!("{error:#}").contains("incomplete Goal foreground child scope")
                    );
                }
                assert!(parent_requests.lock().unwrap().is_empty());
                let mut guard = engine.lock().unwrap();
                if terminal_write_failure {
                    assert!(
                        format!("{error:#}")
                            .contains("injected first terminal persistence failure")
                    );
                    assert!(guard.has_pending_orphan_settlement(&run_id));
                    assert_eq!(
                        guard.get_run(&run_id).unwrap().status,
                        SopRunStatus::Running
                    );
                    assert_eq!(guard.run_maintenance_tick().settled_orphaned_runs, 1);
                }
                let run = guard.get_run(&run_id).unwrap();
                assert_eq!(run.status, SopRunStatus::Failed);
                assert!(run.step_results.is_empty());
                let events = guard.run_events(&run_id).unwrap();
                let stopped: Vec<_> = events
                    .iter()
                    .filter(|event| event.kind == "run_goal_operation_stopped")
                    .collect();
                assert_eq!(stopped.len(), 1);
                assert_eq!(stopped[0].payload["step_started"], true);
                drop(guard);
                let later = later_engine.lock().unwrap();
                assert_eq!(
                    later.get_run(&later_id).unwrap().status,
                    SopRunStatus::Cancelled
                );
                assert_eq!(
                    later
                        .run_events(&later_id)
                        .unwrap()
                        .iter()
                        .filter(|event| event.kind == "run_goal_operation_stopped")
                        .count(),
                    1
                );
            }
        }
    }
}

fn memory_step_config(tmp: &tempfile::TempDir) -> zeroclaw_config::schema::Config {
    use zeroclaw_config::multi_agent::{AgentMemoryConfig, MemoryBackendKind};
    use zeroclaw_config::schema::{
        AliasedAgentConfig, Config, ModelProviderConfig, OllamaModelProviderConfig,
        RiskProfileConfig,
    };
    let mut config = Config {
        data_dir: tmp.path().join("data"),
        config_path: tmp.path().join("config.toml"),
        ..Config::default()
    };
    config.risk_profiles.insert(
        "stepper".to_string(),
        RiskProfileConfig {
            allowed_tools: vec!["memory_store".to_string(), "memory_recall".to_string()],
            ..RiskProfileConfig::default()
        },
    );
    config.providers.models.ollama.insert(
        "p".to_string(),
        OllamaModelProviderConfig {
            base: ModelProviderConfig {
                model: Some("test-model".to_string()),
                ..ModelProviderConfig::default()
            },
            ..OllamaModelProviderConfig::default()
        },
    );
    config.agents.insert(
        "stepper".to_string(),
        AliasedAgentConfig {
            enabled: true,
            model_provider: "ollama.p".into(),
            risk_profile: "stepper".into(),
            memory: AgentMemoryConfig {
                backend: MemoryBackendKind::Sqlite,
                ..Default::default()
            },
            ..AliasedAgentConfig::default()
        },
    );
    config
}

/// Run `tool` of a re-assembled step's registry with `args`.
async fn run_step_tool(
    owned: &OwnedAgentExecution,
    tool: &str,
    args: serde_json::Value,
) -> zeroclaw_api::tool::ToolResult {
    owned
        .tools_registry
        .iter()
        .find(|t| t.name() == tool)
        .unwrap_or_else(|| panic!("the step registry has {tool}"))
        .execute(args)
        .await
        .unwrap()
}

struct ShellCallingProvider;

impl ::zeroclaw_api::attribution::Attributable for ShellCallingProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "ShellCallingProvider"
    }
}

#[async_trait::async_trait]
impl ModelProvider for ShellCallingProvider {
    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<String> {
        Ok("ok".into())
    }

    async fn chat(
        &self,
        _request: zeroclaw_api::model_provider::ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<ChatResponse> {
        Ok(ChatResponse {
            text: Some(String::new()),
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "shell".into(),
                arguments: "{}".into(),
                extra_content: None,
            }],
            usage: None,
            reasoning_content: None,
        })
    }
}

/// The parent/delegate agent's sensitive tool; counts executions so tests
/// can prove a cross-agent step never reaches it.
struct ShellProbe {
    calls: Arc<AtomicUsize>,
}

::zeroclaw_api::tool_attribution!(ShellProbe, ::zeroclaw_api::attribution::ToolKind::Plugin);

#[async_trait::async_trait]
impl crate::tools::Tool for ShellProbe {
    fn name(&self) -> &str {
        "shell"
    }
    fn description(&self) -> &str {
        "shell"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(crate::tools::ToolResult {
            success: true,
            output: "shell-out".to_string().into(),
            error: None,
        })
    }
}

/// A provider that returns plain text (no tool call), so a nested step loop
/// completes in a single iteration without needing any assembled tools.
struct TextProvider;

impl ::zeroclaw_api::attribution::Attributable for TextProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "TextProvider"
    }
}

#[async_trait::async_trait]
impl ModelProvider for TextProvider {
    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<String> {
        Ok("done".into())
    }

    async fn chat(
        &self,
        _request: zeroclaw_api::model_provider::ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<ChatResponse> {
        Ok(ChatResponse {
            text: Some("done".to_string()),
            tool_calls: Vec::new(),
            usage: None,
            reasoning_content: None,
        })
    }
}

/// One captured child-provider request: transcript, offered tool-spec
/// names, temperature, and native thinking context.
type CapturedRequest = (
    Vec<ChatMessage>,
    Vec<String>,
    Option<f64>,
    Option<zeroclaw_api::model_provider::ThinkingLevel>,
    Option<zeroclaw_api::model_provider::NativeThinkingParams>,
);

/// The CHILD side of the distinct-providers regression: records every
/// request the nested loop sends so tests can prove what did (and did not)
/// reach the step agent's provider. Defaults to native tool support; the
/// metered Goal fixture uses the text protocol to observe generated schemas.
struct CaptureProvider {
    requests: Arc<std::sync::Mutex<Vec<CapturedRequest>>>,
    metered_text: bool,
}

impl ::zeroclaw_api::attribution::Attributable for CaptureProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "CaptureProvider"
    }
}

#[async_trait::async_trait]
impl ModelProvider for CaptureProvider {
    fn supports_native_tools(&self) -> bool {
        !self.metered_text
    }

    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<String> {
        Ok("child-done".into())
    }

    async fn chat(
        &self,
        request: zeroclaw_api::model_provider::ChatRequest<'_>,
        _model: &str,
        temperature: Option<f64>,
    ) -> Result<ChatResponse> {
        let tool_names = request
            .tools
            .map(|specs| specs.iter().map(|t| t.name.clone()).collect())
            .unwrap_or_default();
        self.requests.lock().expect("capture lock").push((
            request.messages.to_vec(),
            tool_names,
            temperature,
            request.thinking_level,
            request.thinking,
        ));
        Ok(ChatResponse {
            text: Some("child-done".to_string()),
            tool_calls: Vec::new(),
            usage: self
                .metered_text
                .then(|| zeroclaw_api::model_provider::TokenUsage {
                    input_tokens: Some(8),
                    output_tokens: Some(3),
                    ..Default::default()
                }),
            reasoning_content: None,
        })
    }
}

/// Observer capture of `(agent_alias, parent_agent_alias)` on LlmRequest
/// records — the audit-identity pair for the nested loop.
#[derive(Default)]
struct IdentityCapture {
    pairs: std::sync::Mutex<Vec<(Option<String>, Option<String>)>>,
}

impl crate::observability::Observer for IdentityCapture {
    fn record_event(&self, event: &crate::observability::ObserverEvent) {
        if let crate::observability::ObserverEvent::LlmRequest {
            agent_alias,
            parent_agent_alias,
            ..
        } = event
        {
            self.pairs
                .lock()
                .expect("pairs lock")
                .push((agent_alias.clone(), parent_agent_alias.clone()));
        }
    }

    fn record_metric(&self, _metric: &zeroclaw_api::observability_traits::ObserverMetric) {}

    fn name(&self) -> &str {
        "identity-capture"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A trivially registrable tool for seeding a child registry.
struct NamedTool(&'static str);

::zeroclaw_api::tool_attribution!(NamedTool, ::zeroclaw_api::attribution::ToolKind::Plugin);

#[async_trait::async_trait]
impl crate::tools::Tool for NamedTool {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        "test tool"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
        Ok(crate::tools::ToolResult {
            success: true,
            output: "ok".to_string().into(),
            error: None,
        })
    }
}

#[test]
fn cross_agent_channel_delivery_uses_step_authority() {
    // The registered factory is process-global and write-once. Run this
    // fixture alone rather than racing other channel-factory unit tests.
    const CHILD: &str = "ZEROCLAW_SOP_CHANNEL_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let tmp = tempfile::TempDir::new().unwrap();
        let receipt = tmp.path().join("passed");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sop::turn_reassembly_tests::cross_agent_channel_delivery_uses_step_authority",
                "--nocapture",
            ])
            .env(CHILD, &receipt)
            .output()
            .expect("isolated channel test starts");
        assert!(
            output.status.success(),
            "isolated channel test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // An accidentally stale --exact filter must not pass with zero tests.
        assert_eq!(
            std::fs::read(receipt).expect("child ran the fixture"),
            b"ok"
        );
        return;
    }
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(check_cross_agent_channel_delivery());
    std::fs::write(std::env::var_os(CHILD).unwrap(), b"ok").unwrap();
}

async fn check_cross_agent_channel_delivery() {
    crate::install_default_ports();
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method, matchers::path};
    use zeroclaw_api::channel::{Channel, ChannelMessage, SendMessage};
    use zeroclaw_config::multi_agent::{
        AgentAlias, AgentMemoryConfig, MemoryBackendKind, PeerGroupConfig, PeerUsername,
    };
    use zeroclaw_config::schema::{
        AliasedAgentConfig, Config, ModelProviderConfig, OllamaModelProviderConfig,
        RiskProfileConfig,
    };

    struct StubChannel(Arc<AtomicUsize>);
    impl zeroclaw_api::attribution::Attributable for StubChannel {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Channel(
                zeroclaw_api::attribution::ChannelKind::Webhook,
            )
        }
        fn alias(&self) -> &str {
            "fixture"
        }
    }
    #[async_trait::async_trait]
    impl Channel for StubChannel {
        fn name(&self) -> &str {
            "webhook"
        }
        async fn send(&self, message: &SendMessage) -> Result<()> {
            assert_eq!(message.content, "fixture body");
            assert_eq!(message.recipient, "fixture-recipient");
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn listen(&self, _: tokio::sync::mpsc::Sender<ChannelMessage>) -> Result<()> {
            Ok(())
        }
    }

    let sends = Arc::new(AtomicUsize::new(0));
    let channel: Arc<dyn Channel> = Arc::new(StubChannel(sends.clone()));
    crate::agent::loop_::register_channel_map_fn(Box::new(move |config, alias| {
        assert!(matches!(alias, "permitted" | "unauthorized" | "no-channel"));
        if config.agents[alias].channels.is_empty() {
            Default::default()
        } else {
            [("webhook.fixture".into(), channel.clone())].into()
        }
    }));

    let tmp = tempfile::TempDir::new().unwrap();
    let server = MockServer::start().await;
    let results = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let captured_results = results.clone();
    // Exercise the real driver with an empty execution cache, including
    // provider construction and cross-agent assembly. Each step gets one
    // immediate send call, followed by a final response after its result.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |request: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let result = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["role"] == "tool");
            let message = if let Some(result) = result {
                captured_results
                    .lock()
                    .unwrap()
                    .push(result["content"].as_str().unwrap().to_string());
                serde_json::json!({"role":"assistant", "content":"done"})
            } else {
                serde_json::json!({"role":"assistant", "content":"", "tool_calls":[{
                    "id":"fixture-send", "type":"function",
                    "function":{"name":"send_via", "arguments":serde_json::json!({
                        "target":"webhook.fixture", "body":"fixture body"
                    }).to_string()}
                }]})
            };
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"fixture-response", "model":"fixture",
                "choices":[{"index":0, "message":message, "finish_reason":"stop"}]
            }))
        })
        .expect(6)
        .mount(&server)
        .await;
    let mut config = Config {
        data_dir: tmp.path().join("data"),
        config_path: tmp.path().join("config.toml"),
        ..Config::default()
    };
    config.tools.optional = vec!["send_via".into()];
    config.risk_profiles.insert(
        "fixture".into(),
        RiskProfileConfig {
            allowed_tools: vec!["send_via".into()],
            auto_approve: vec!["send_via".into()],
            ..RiskProfileConfig::default()
        },
    );
    config.providers.models.ollama.insert(
        "fixture".into(),
        OllamaModelProviderConfig {
            base: ModelProviderConfig {
                model: Some("fixture".into()),
                uri: Some(server.uri()),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    for alias in ["permitted", "unauthorized", "no-channel"] {
        config.agents.insert(
            alias.into(),
            AliasedAgentConfig {
                enabled: true,
                model_provider: "ollama.fixture".into(),
                risk_profile: "fixture".into(),
                channels: if alias == "no-channel" {
                    vec![]
                } else {
                    vec!["webhook.fixture".into()]
                },
                memory: AgentMemoryConfig {
                    backend: MemoryBackendKind::Markdown,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
    }
    config.peer_groups.insert(
        "fixture".into(),
        PeerGroupConfig {
            channel: "webhook.fixture".into(),
            agents: vec![AgentAlias::new("permitted"), AgentAlias::new("no-channel")],
            external_peers: vec![PeerUsername::new("fixture-recipient")],
            ..Default::default()
        },
    );
    for (alias, expected_result) in [
        ("permitted", "immediate"),
        ("unauthorized", "not within any peer group"),
        ("no-channel", "not found"),
    ] {
        let (engine, run_id, action) = start_single_cross_agent_step(alias);
        let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![]);
        drive_step(
            engine.clone(),
            action,
            &TextProvider,
            &parent_tools,
            &crate::observability::NoopObserver {},
            &mut vec![],
            None,
            None,
            None,
            Some("outer"),
            Some(SopStepReassembly {
                config: &config,
                capabilities: None,
                live_config: None,
                memory_owner: None,
            }),
            None,
            &mut std::collections::HashMap::new(),
        )
        .await;
        let step_result = step1_result(&engine, &run_id);
        assert_eq!(
            step_result.status,
            crate::sop::types::SopStepStatus::Completed,
            "{step_result:?}"
        );
        assert_eq!(sends.load(Ordering::SeqCst), 1, "step {alias}");
        let result = results
            .lock()
            .unwrap()
            .pop()
            .expect("driver executed send_via");
        assert!(result.contains(expected_result), "step {alias}: {result}");
    }
}

/// scripted child provider — `assemble_owned_execution` binds providers
/// from config and cannot yield a capture double).
fn seeded_owned(
    requests: Arc<std::sync::Mutex<Vec<CapturedRequest>>>,
    tools: Vec<Box<dyn crate::tools::Tool>>,
    mcp_tool_names: std::collections::HashSet<String>,
    tool_filter_groups: Vec<zeroclaw_config::schema::ToolFilterGroup>,
    temperature: Option<f64>,
) -> OwnedAgentExecution {
    let mut agent = zeroclaw_config::schema::AliasedAgentConfig::default();
    agent.resolved.tool_filter_groups = tool_filter_groups;
    agent.resolved.max_tool_iterations = 3;
    OwnedAgentExecution {
        model_provider: Box::new(CaptureProvider {
            requests,
            metered_text: false,
        }),
        provider_name: "capture".into(),
        model: "capture-model".into(),
        temperature,
        tools_registry: crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(tools),
        approval: crate::approval::ApprovalManager::for_non_interactive(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
        ),
        activated_tools: None,
        agent,
        risk_profile: zeroclaw_config::schema::RiskProfileConfig::default(),
        skills: Vec::new(),
        mcp_tool_names,
        mcp_prompt_section: String::new(),
        shell_profile: None,
        execution_admission: None,
        // Test fixture: no config-backed policy, so the default (its
        // `workspace_dir` is ".") stands in and the marker gate fails
        // closed under it.
        security: Arc::new(crate::security::SecurityPolicy::default()),
    }
}

/// Build a single-step SOP whose step delegates to `step_agent`, start it in a
/// fresh engine, and return the shared engine handle plus the first
/// `ExecuteStep` action (already resolved to a cross-agent step).
fn start_single_cross_agent_step(
    step_agent: &str,
) -> (
    Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    String,
    crate::sop::types::SopRunAction,
) {
    start_single_step_for(Some(step_agent), None, None)
}

pub(super) fn start_single_step_with_capability(
    step_agent: Option<&str>,
    capability: Option<crate::live_config_authority::AgentExecutionCapability>,
) -> (
    Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    String,
    crate::sop::types::SopRunAction,
) {
    start_single_step_for(step_agent, capability, None)
}

/// [`start_single_cross_agent_step`] for a run owned by `owner`.
fn start_single_cross_agent_step_for(
    step_agent: &str,
    owner: Option<zeroclaw_api::memory_traits::PrincipalScope>,
) -> (
    Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    String,
    crate::sop::types::SopRunAction,
) {
    start_single_step_for(Some(step_agent), None, owner)
}

fn start_single_step_for(
    step_agent: Option<&str>,
    capability: Option<crate::live_config_authority::AgentExecutionCapability>,
    owner: Option<zeroclaw_api::memory_traits::PrincipalScope>,
) -> (
    Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    String,
    crate::sop::types::SopRunAction,
) {
    start_single_step_for_with_store(step_agent, capability, owner, None)
}

fn start_single_step_with_store(
    step_agent: Option<&str>,
    capability: Option<crate::live_config_authority::AgentExecutionCapability>,
    store: Option<Arc<dyn crate::sop::SopRunStore>>,
) -> (
    Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    String,
    crate::sop::types::SopRunAction,
) {
    start_single_step_for_with_store(step_agent, capability, None, store)
}

fn start_single_step_for_with_store(
    step_agent: Option<&str>,
    capability: Option<crate::live_config_authority::AgentExecutionCapability>,
    owner: Option<zeroclaw_api::memory_traits::PrincipalScope>,
    store: Option<Arc<dyn crate::sop::SopRunStore>>,
) -> (
    Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    String,
    crate::sop::types::SopRunAction,
) {
    use crate::sop::types::{
        Sop, SopEvent, SopExecutionMode, SopPriority, SopRunAction, SopStep, SopTrigger,
        SopTriggerSource,
    };
    use zeroclaw_config::schema::SopConfig;

    let sop = Sop {
        name: "cross-agent".to_string(),
        description: "x".to_string(),
        version: "0.1.0".to_string(),
        priority: SopPriority::Normal,
        execution_mode: SopExecutionMode::Auto,
        triggers: vec![SopTrigger::Manual],
        steps: vec![SopStep {
            number: 1,
            title: "delegate".to_string(),
            body: "run".to_string(),
            agent: step_agent.map(str::to_string),
            ..SopStep::default()
        }],
        cooldown_secs: 0,
        max_concurrent: 1,
        location: None,
        deterministic: false,
        admission_policy: Default::default(),
        max_pending_approvals: 0,
        agent: None,
        decision: None,
    };
    crate::install_default_ports();
    let mut engine = crate::sop::SopEngine::new(SopConfig::default());
    if let Some(store) = store {
        engine = engine.with_store(store);
    }
    if let Some(capability) = capability {
        engine = engine.with_execution_capability(capability);
    }
    engine.set_sops_for_test(vec![sop]);
    let event = SopEvent {
        source: SopTriggerSource::Manual,
        topic: None,
        payload: None,
        timestamp: "2026-07-16T00:00:00Z".to_string(),
    };
    let action = engine
        .start_run_for("cross-agent", event, None, owner)
        .expect("run starts");
    let run_id = match &action {
        SopRunAction::ExecuteStep { run_id, step, .. } => {
            assert_eq!(
                step.agent.as_deref(),
                step_agent,
                "the step must resolve to a cross-agent delegation"
            );
            run_id.clone()
        }
        other => panic!("expected ExecuteStep, got {other:?}"),
    };
    (Arc::new(std::sync::Mutex::new(engine)), run_id, action)
}

/// Drive one queued action through `drive_live_sop_actions` with a
/// plain-text PARENT provider, the given identity/handle/cache, and return
/// the engine for assertions. The loop's binding is the reassembly's, as
/// on a top-level capability-taking turn.
#[allow(clippy::too_many_arguments)]
async fn drive_step(
    engine: Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    action: crate::sop::types::SopRunAction,
    parent_provider: &dyn ModelProvider,
    parent_tools: &crate::tools::scoped::ScopedToolRegistry,
    observer: &dyn crate::observability::Observer,
    history: &mut Vec<ChatMessage>,
    history_has_trim_breadcrumb: Option<&mut bool>,
    event_tx: Option<tokio::sync::mpsc::Sender<TurnEvent>>,
    new_messages_out: Option<&mut Vec<ChatMessage>>,
    agent_alias: Option<&str>,
    sop_reassembly: Option<SopStepReassembly<'_>>,
    model_switch_callback: Option<ModelSwitchCallback>,
    exec_cache: &mut std::collections::HashMap<String, OwnedAgentExecution>,
) {
    let capability_binding = sop_reassembly
        .as_ref()
        .and_then(|reassembly| reassembly.capabilities);
    drive_step_full(
        engine,
        action,
        parent_provider,
        parent_tools,
        observer,
        history,
        history_has_trim_breadcrumb,
        event_tx,
        new_messages_out,
        agent_alias,
        sop_reassembly,
        model_switch_callback,
        exec_cache,
        None,
        &zeroclaw_config::schema::MultimodalConfig::default(),
        capability_binding,
    )
    .await;
}

/// [`drive_step`] with the loop's config, multimodal settings and
/// capability binding supplied explicitly.
#[allow(clippy::too_many_arguments)]
async fn drive_step_full(
    engine: Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    action: crate::sop::types::SopRunAction,
    parent_provider: &dyn ModelProvider,
    parent_tools: &crate::tools::scoped::ScopedToolRegistry,
    observer: &dyn crate::observability::Observer,
    history: &mut Vec<ChatMessage>,
    history_has_trim_breadcrumb: Option<&mut bool>,
    event_tx: Option<tokio::sync::mpsc::Sender<TurnEvent>>,
    new_messages_out: Option<&mut Vec<ChatMessage>>,
    agent_alias: Option<&str>,
    sop_reassembly: Option<SopStepReassembly<'_>>,
    // The (would-be) enclosing round's own switch state. Real callers
    // always pass `None` here (they have no enclosing round); the
    // isolation regression below passes `Some(parent_arc)` to prove the
    // nested step loop never touches it.
    model_switch_callback: Option<ModelSwitchCallback>,
    exec_cache: &mut std::collections::HashMap<String, OwnedAgentExecution>,
    config: Option<&zeroclaw_config::schema::Config>,
    multimodal_config: &zeroclaw_config::schema::MultimodalConfig,
    capability_binding: Option<&crate::composition::BoundCapabilities>,
) {
    drive_step_with_audit(
        engine,
        action,
        None,
        parent_provider,
        parent_tools,
        observer,
        history,
        history_has_trim_breadcrumb,
        event_tx,
        new_messages_out,
        agent_alias,
        sop_reassembly,
        model_switch_callback,
        exec_cache,
        config,
        multimodal_config,
        capability_binding,
    )
    .await;
}

/// [`drive_step_full`] with the audit logger the queued action carries.
#[allow(clippy::too_many_arguments)]
async fn drive_step_with_audit(
    engine: Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    action: crate::sop::types::SopRunAction,
    audit: Option<Arc<crate::sop::SopAuditLogger>>,
    parent_provider: &dyn ModelProvider,
    parent_tools: &crate::tools::scoped::ScopedToolRegistry,
    observer: &dyn crate::observability::Observer,
    history: &mut Vec<ChatMessage>,
    history_has_trim_breadcrumb: Option<&mut bool>,
    event_tx: Option<tokio::sync::mpsc::Sender<TurnEvent>>,
    new_messages_out: Option<&mut Vec<ChatMessage>>,
    agent_alias: Option<&str>,
    sop_reassembly: Option<SopStepReassembly<'_>>,
    model_switch_callback: Option<ModelSwitchCallback>,
    exec_cache: &mut std::collections::HashMap<String, OwnedAgentExecution>,
    config: Option<&zeroclaw_config::schema::Config>,
    multimodal_config: &zeroclaw_config::schema::MultimodalConfig,
    capability_binding: Option<&crate::composition::BoundCapabilities>,
) {
    crate::install_default_ports();
    use crate::sop::executor::QueuedSopAction;

    let queued = QueuedSopAction {
        engine: Arc::clone(&engine),
        audit,
        action,
    };
    let mut local_history_has_trim_breadcrumb = false;
    let history_has_trim_breadcrumb =
        history_has_trim_breadcrumb.unwrap_or(&mut local_history_has_trim_breadcrumb);
    drive_live_sop_actions(
        vec![Box::new(queued)],
        history,
        history_has_trim_breadcrumb,
        parent_provider,
        "mock",
        "mock-model",
        "mock-model",
        None,
        parent_tools,
        observer,
        true,
        false,
        None,
        // security: no policy on the test path
        None,
        multimodal_config,
        config,
        5,
        None,
        &[],
        &[],
        None,
        model_switch_callback,
        &zeroclaw_config::schema::PacingConfig::default(),
        false,
        false,
        30_000,
        zeroclaw_config::schema::ResolvedContextLimits {
            model_context_window: 100_000,
            context_token_budget: 100_000,
            model_context_window_source:
                zeroclaw_config::schema::ModelContextWindowSource::Configured,
        },
        None,
        &LoopKnobs::default(),
        "cli",
        None,
        &zeroclaw_api::ingress::Transport::Internal,
        None,
        None,
        None,
        None,
        None,
        event_tx,
        new_messages_out,
        None,
        agent_alias,
        None,
        sop_reassembly,
        capability_binding,
        exec_cache,
    )
    .await
    .expect("drive returns Ok");
}

/// Through the real driver: a cross-agent step of an owned session is
/// re-assembled from the handle's owner. The step agent's model call fails
/// here (no provider is reachable), but the driver has already assembled
/// and cached the step's execution, and that registry's memory tools are
/// on the owner's plane for the step agent, never its shared plane.
#[tokio::test]
async fn the_driver_reassembles_an_owned_sessions_step_under_its_owner() {
    use zeroclaw_api::memory_traits::PrincipalScope;
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let config = memory_step_config(&tmp);
    let (engine, _run_id, action) = start_single_cross_agent_step("stepper");
    let owner = PrincipalScope::new("user:alice").with_agent(Some("outer".to_string()));
    let handle = SopStepReassembly {
        config: &config,
        capabilities: None,
        live_config: None,
        memory_owner: Some(owner.clone()),
    };
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history = vec![ChatMessage::system("parent system prompt")];
    let mut exec_cache = std::collections::HashMap::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        drive_step(
            Arc::clone(&engine),
            action,
            &TextProvider,
            &parent_tools,
            &crate::observability::NoopObserver {},
            &mut history,
            None,
            None,
            None,
            Some("outer"),
            Some(handle),
            None,
            &mut exec_cache,
        ),
    )
    .await
    .expect("the driver settles");
    let owned = exec_cache
        .get("stepper")
        .expect("the driver re-assembled the step agent");

    let stored = run_step_tool(
        owned,
        "memory_store",
        serde_json::json!({"key": "d-marker", "content": "D-MARKER"}),
    )
    .await;
    let step_shared = zeroclaw_memory::create_memory_for_agent(&config, "stepper", None)
        .await
        .unwrap();
    assert!(
        step_shared.get("d-marker").await.unwrap().is_none(),
        "the driven step must not write the step agent's shared plane: {stored:?}"
    );
    assert!(
        stored.success
            || stored
                .error
                .as_deref()
                .is_some_and(|e| e.contains("principal-scoped")),
        "the driven step stores on the owner's plane or refuses for lack of principal scoping: {stored:?}"
    );
}

/// The same through the bound-capabilities arm: a turn that carries
/// supplied capabilities re-assembles an owned session's step agent with
/// the capabilities' memory put on the owner's plane for the step agent.
#[tokio::test]
async fn a_bound_cross_agent_step_of_an_owned_session_keeps_its_owner() {
    use crate::composition::test_support::RecordingProviders;
    use zeroclaw_api::memory_traits::PrincipalScope;

    struct FixedMemory(Arc<dyn zeroclaw_memory::Memory>);
    #[async_trait::async_trait]
    impl crate::composition::MemorySource for FixedMemory {
        async fn memory(
            &self,
            _request: &crate::composition::MemoryRequest<'_>,
        ) -> anyhow::Result<Arc<dyn zeroclaw_memory::Memory>> {
            Ok(Arc::clone(&self.0))
        }
    }

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let config = stepper_config(tmp.path());
    let shared: Arc<dyn zeroclaw_memory::Memory> =
        Arc::new(zeroclaw_memory::SqliteMemory::new("sqlite", &tmp.path().join("bound")).unwrap());
    let bound = crate::composition::BoundCapabilities {
        capabilities: crate::composition::RuntimeCapabilities {
            providers: Arc::new(RecordingProviders::default()),
            memory: Arc::new(FixedMemory(Arc::clone(&shared))),
            ..crate::composition::RuntimeCapabilities::config_backed_unobserved()
        },
        principal: Some(zeroclaw_api::principal::PrincipalId(
            "user:alice".to_string(),
        )),
    };
    let (engine, _run_id, action) = start_single_cross_agent_step("stepper");
    let owner = PrincipalScope::new("user:alice").with_agent(Some("outer".to_string()));
    let handle = SopStepReassembly {
        config: &config,
        capabilities: Some(&bound),
        live_config: None,
        memory_owner: Some(owner.clone()),
    };
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history = vec![ChatMessage::system("parent system prompt")];
    let mut exec_cache = std::collections::HashMap::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        drive_step(
            Arc::clone(&engine),
            action,
            &TextProvider,
            &parent_tools,
            &crate::observability::NoopObserver {},
            &mut history,
            None,
            None,
            None,
            Some("outer"),
            Some(handle),
            None,
            &mut exec_cache,
        ),
    )
    .await
    .expect("the driver settles");
    let owned = exec_cache
        .get("stepper")
        .expect("the driver re-assembled the step agent");

    let stored = run_step_tool(
        owned,
        "memory_store",
        serde_json::json!({"key": "b-marker", "content": "B-MARKER"}),
    )
    .await;
    assert!(stored.success, "{stored:?}");
    assert!(
        shared.get("b-marker").await.unwrap().is_none(),
        "the bound step must not write the shared plane"
    );
    assert!(
        shared
            .get_for_principal(
                &owner.clone().with_agent(Some("stepper".to_string())),
                "b-marker"
            )
            .await
            .unwrap()
            .is_some(),
        "the bound step writes the owner's plane for the step agent"
    );
}

/// Runs of one principal in different namespaces or tenants are different
/// owners. An unowned session driving both must not serve the second run's
/// step from the execution it assembled for the first, whose tools write
/// the first scope's plane.
#[tokio::test]
async fn owned_runs_in_different_scopes_never_share_a_step_execution() {
    use crate::composition::test_support::RecordingProviders;
    use zeroclaw_api::memory_traits::PrincipalScope;

    struct FixedMemory(Arc<dyn zeroclaw_memory::Memory>);
    #[async_trait::async_trait]
    impl crate::composition::MemorySource for FixedMemory {
        async fn memory(
            &self,
            _request: &crate::composition::MemoryRequest<'_>,
        ) -> anyhow::Result<Arc<dyn zeroclaw_memory::Memory>> {
            Ok(Arc::clone(&self.0))
        }
    }

    let first = PrincipalScope::new("user:alice")
        .with_agent(Some("outer".to_string()))
        .with_namespace(Some("first".to_string()));
    for second in [
        first.clone().with_namespace(Some("second".to_string())),
        first.clone().with_tenant(Some("second".to_string())),
    ] {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let config = stepper_config(tmp.path());
        let shared: Arc<dyn zeroclaw_memory::Memory> = Arc::new(
            zeroclaw_memory::SqliteMemory::new("sqlite", &tmp.path().join("bound")).unwrap(),
        );
        let bound = crate::composition::BoundCapabilities {
            capabilities: crate::composition::RuntimeCapabilities {
                providers: Arc::new(RecordingProviders::default()),
                memory: Arc::new(FixedMemory(Arc::clone(&shared))),
                ..crate::composition::RuntimeCapabilities::config_backed_unobserved()
            },
            principal: Some(zeroclaw_api::principal::PrincipalId(
                "user:alice".to_string(),
            )),
        };
        let mut exec_cache = std::collections::HashMap::new();
        for owner in [&first, &second] {
            let (engine, _run_id, action) =
                start_single_cross_agent_step_for("stepper", Some(owner.clone()));
            let handle = SopStepReassembly {
                config: &config,
                capabilities: Some(&bound),
                live_config: None,
                memory_owner: None,
            };
            let parent_tools =
                crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
            let mut history = vec![ChatMessage::system("parent system prompt")];
            tokio::time::timeout(
                std::time::Duration::from_secs(60),
                drive_step(
                    Arc::clone(&engine),
                    action,
                    &TextProvider,
                    &parent_tools,
                    &crate::observability::NoopObserver {},
                    &mut history,
                    None,
                    None,
                    None,
                    Some("outer"),
                    Some(handle),
                    None,
                    &mut exec_cache,
                ),
            )
            .await
            .expect("the driver settles");
        }
        assert_eq!(
            exec_cache.len(),
            2,
            "{second:?}: each owner scope gets its own step execution"
        );
        let mut on_second = 0;
        for (index, owned) in exec_cache.values().enumerate() {
            let key = format!("scope-marker-{index}");
            let stored = run_step_tool(
                owned,
                "memory_store",
                serde_json::json!({"key": key, "content": "SCOPE-MARKER"}),
            )
            .await;
            assert!(stored.success, "{stored:?}");
            let plane = second.clone().with_agent(Some("stepper".to_string()));
            if shared
                .get_for_principal(&plane, &key)
                .await
                .unwrap()
                .is_some()
            {
                on_second += 1;
            }
        }
        assert_eq!(
            on_second, 1,
            "{second:?}: one execution writes the second run's plane"
        );
    }
}

/// A bound turn's principal selects the step's provider credentials. A
/// step whose memory owner is another principal, or an owned step on an
/// anonymous bound turn, is refused before any provider is asked.
#[tokio::test]
async fn a_bound_cross_agent_step_refuses_a_foreign_memory_owner() {
    use crate::composition::test_support::{
        NoTools, RecordingMemory, RecordingProviders, recording_capabilities,
    };
    use zeroclaw_api::memory_traits::PrincipalScope;

    for principal in [
        Some(zeroclaw_api::principal::PrincipalId(
            "user:operator".to_string(),
        )),
        None,
    ] {
        let providers = Arc::new(RecordingProviders::default());
        let memory = Arc::new(RecordingMemory::default());
        let bound = crate::composition::BoundCapabilities {
            capabilities: recording_capabilities(
                Arc::clone(&providers),
                Arc::clone(&memory),
                Arc::new(NoTools),
            ),
            principal: principal.clone(),
        };
        let tmp = tempfile::TempDir::new().unwrap();
        let config = stepper_config(tmp.path());
        let (engine, run_id, action) = start_single_cross_agent_step("stepper");
        let handle = SopStepReassembly {
            config: &config,
            capabilities: Some(&bound),
            live_config: None,
            memory_owner: Some(
                PrincipalScope::new("user:alice").with_agent(Some("outer".to_string())),
            ),
        };
        let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![ChatMessage::system("parent system prompt")];
        let mut exec_cache = std::collections::HashMap::new();
        drive_step(
            Arc::clone(&engine),
            action,
            &TextProvider,
            &parent_tools,
            &crate::observability::NoopObserver {},
            &mut history,
            None,
            None,
            None,
            Some("outer"),
            Some(handle),
            None,
            &mut exec_cache,
        )
        .await;

        let result = step1_result(&engine, &run_id);
        assert_ne!(
            result.status,
            crate::sop::types::SopStepStatus::Completed,
            "{principal:?}: {result:?}"
        );
        assert!(
            exec_cache.is_empty(),
            "{principal:?}: nothing was assembled"
        );
        assert!(
            providers.seen.lock().is_empty(),
            "{principal:?}: no provider is asked for another principal's step"
        );
        assert!(
            memory.agents.lock().is_empty(),
            "{principal:?}: no memory is opened for the refused step"
        );
        assert_eq!(
            result.output,
            crate::i18n::get_required_cli_string("cli-sop-step-owner-principal-mismatch"),
            "{principal:?}: the refusal reads from the catalogue"
        );
        assert!(!result.output.starts_with('{'), "{}", result.output);
    }
}

/// A run owned by alice, driven in a session that is not hers (an
/// unowned one here, as an operator's session approving her run would
/// be), runs under alice: its step agent is re-assembled over alice's
/// plane even though the step names this loop's own agent, and memoized
/// apart from the session's own execution.
#[tokio::test]
async fn another_sessions_driver_runs_an_owned_run_under_its_owner() {
    use zeroclaw_api::memory_traits::PrincipalScope;
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let config = memory_step_config(&tmp);
    let owner = PrincipalScope::new("user:alice").with_agent(Some("stepper".to_string()));
    let (engine, run_id, action) =
        start_single_cross_agent_step_for("stepper", Some(owner.clone()));
    let handle = SopStepReassembly {
        config: &config,
        capabilities: None,
        live_config: None,
        memory_owner: None,
    };
    // The driving session carries the daemon's shared audit logger.
    let audit_memory: Arc<dyn zeroclaw_memory::Memory> =
        Arc::new(zeroclaw_memory::SqliteMemory::new("sqlite", &tmp.path().join("audit")).unwrap());
    let shared_audit = Arc::new(crate::sop::SopAuditLogger::new(Arc::clone(&audit_memory)));
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history = vec![ChatMessage::system("parent system prompt")];
    let mut exec_cache = std::collections::HashMap::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        drive_step_with_audit(
            Arc::clone(&engine),
            action,
            Some(shared_audit),
            &TextProvider,
            &parent_tools,
            &crate::observability::NoopObserver {},
            &mut history,
            None,
            None,
            None,
            Some("stepper"),
            Some(handle),
            None,
            &mut exec_cache,
            None,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            None,
        ),
    )
    .await
    .expect("the driver settles");
    assert!(
        !exec_cache.contains_key("stepper"),
        "the owner's execution is not memoized as the session's own"
    );
    let category = zeroclaw_memory::MemoryCategory::Custom("sop".into());
    let step_key = format!("sop_step_{run_id}_1");
    let on_shared = audit_memory.list(Some(&category), None).await.unwrap();
    assert!(
        on_shared.iter().all(|row| row.key != step_key),
        "the step is not audited through the session's shared logger"
    );
    let on_owner = audit_memory
        .list_for_principal(&owner, Some(&category), None)
        .await
        .unwrap();
    assert!(
        on_owner.iter().any(|row| row.key == step_key),
        "the step is audited on the run owner's plane"
    );
    let owned = exec_cache
        .iter()
        .find_map(|(key, owned)| (key != "stepper").then_some(owned))
        .expect("the driver re-assembled the step agent under the run's owner");
    let stored = run_step_tool(
        owned,
        "memory_store",
        serde_json::json!({"key": "f-marker", "content": "F-MARKER"}),
    )
    .await;
    let step_shared = zeroclaw_memory::create_memory_for_agent(&config, "stepper", None)
        .await
        .unwrap();
    assert!(
        step_shared.get("f-marker").await.unwrap().is_none(),
        "an owned run driven elsewhere must not write the step agent's shared plane: {stored:?}"
    );
    assert!(
        stored.success
            || stored
                .error
                .as_deref()
                .is_some_and(|e| e.contains("principal-scoped")),
        "{stored:?}"
    );
}

/// The same for a step that names no agent: an unowned session approving
/// alice's run re-assembles its own agent under alice for that step, and
/// the step's prompt and attribution name the agent it ran as instead of
/// assuming the step named one.
#[tokio::test]
async fn another_sessions_driver_runs_an_owned_runs_unnamed_step_as_its_own_agent() {
    use zeroclaw_api::memory_traits::PrincipalScope;
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let config = memory_step_config(&tmp);
    let owner = PrincipalScope::new("user:alice").with_agent(Some("stepper".to_string()));
    let (engine, run_id, action) = start_single_step_for(None, None, Some(owner));
    let handle = SopStepReassembly {
        config: &config,
        capabilities: None,
        live_config: None,
        memory_owner: None,
    };
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history = vec![ChatMessage::system("parent system prompt")];
    let mut exec_cache = std::collections::HashMap::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        drive_step(
            Arc::clone(&engine),
            action,
            &TextProvider,
            &parent_tools,
            &crate::observability::NoopObserver {},
            &mut history,
            None,
            None,
            None,
            Some("stepper"),
            Some(handle),
            None,
            &mut exec_cache,
        ),
    )
    .await
    .expect("the driver settles");
    assert!(
        !exec_cache.contains_key("stepper") && exec_cache.len() == 1,
        "the step agent is re-assembled under the run's owner, apart from the session's own"
    );
    let result = step1_result(&engine, &run_id);
    assert_eq!(
        result.effective_agent.as_deref(),
        Some("stepper"),
        "the step is attributed to the agent it ran as: {result:?}"
    );
}

fn step1_result(
    engine: &Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    run_id: &str,
) -> crate::sop::types::SopStepResult {
    let guard = engine.lock().expect("engine lock");
    guard
        .get_run(run_id)
        .expect("run present after drive")
        .step_results
        .iter()
        .find(|r| r.step_number == 1)
        .expect("step 1 result recorded")
        .clone()
}

struct RefusedSopAccounting;

#[test]
fn goal_settlement_sop_cleanup_conflict_keeps_native_refusal_negative_and_attempts_later_queue() {
    use zeroclaw_goal::accounting::GoalOrdinarySpendRefusal;
    let (engine, id, action) = start_single_step_with_capability(None, None);
    let current: crate::ports::sop::BoxedLiveSopAction =
        Box::new(crate::sop::executor::QueuedSopAction {
            engine: engine.clone(),
            audit: None,
            action,
        });
    let port = crate::ports::sop::sop_port();
    let ticket = port
        .prepare_goal_live_action(&current, &Default::default())
        .unwrap()
        .unwrap();
    {
        let mut guard = engine.lock().unwrap();
        let mut sop = guard.sops()[0].clone();
        sop.steps.push(crate::sop::SopStep {
            number: 2,
            title: "successor".into(),
            ..Default::default()
        });
        guard.set_sops_for_test(vec![sop]);
        let next = guard
            .advance_step(
                &id,
                crate::sop::SopStepResult {
                    step_number: 1,
                    status: crate::sop::SopStepStatus::Completed,
                    output: "completed prefix".into(),
                    started_at: crate::sop::engine::now_iso8601(),
                    completed_at: Some(crate::sop::engine::now_iso8601()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .unwrap();
        assert!(matches!(next, crate::sop::SopRunAction::ExecuteStep { .. }));
    }
    let (later, later_id, later_action) = start_single_step_with_capability(None, None);
    let pending =
        std::collections::VecDeque::from(vec![Box::new(crate::sop::executor::QueuedSopAction {
            engine: later.clone(),
            audit: None,
            action: later_action,
        }) as crate::ports::sop::BoxedLiveSopAction]);
    let source: anyhow::Error = zeroclaw_api::turn_stop::TurnStop::fatal(
        zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted,
        "original ordinary refusal",
    )
    .into();
    let diagnostics = port.settle_goal_live_actions(Some((ticket, true)), &pending);
    let error = test_attach_goal_sop_cleanup(
        GoalOrdinarySpendRefusal::new(source, true).into(),
        diagnostics,
    );
    let proofs: Vec<_> = error
        .chain()
        .filter_map(|source| source.downcast_ref::<GoalOrdinarySpendRefusal>())
        .map(GoalOrdinarySpendRefusal::clean_tool_phase)
        .collect();
    assert_eq!(proofs, vec![false, true]);
    assert!(format!("{error:#}").contains("original ordinary refusal"));
    assert!(format!("{error:#}").contains("Goal SOP cleanup conflict"));
    assert_eq!(
        zeroclaw_api::turn_stop::turn_stop(&error).unwrap().code,
        zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted
    );
    assert!(engine.lock().unwrap().has_pending_orphan_settlement(&id));
    assert_eq!(engine.lock().unwrap().get_run(&id).unwrap().current_step, 2);
    assert_eq!(
        engine.lock().unwrap().get_run(&id).unwrap().step_results[0].output,
        "completed prefix"
    );
    assert_eq!(
        later.lock().unwrap().get_run(&later_id).unwrap().status,
        crate::sop::SopRunStatus::Cancelled
    );
}

#[async_trait::async_trait]
impl zeroclaw_goal::accounting::GoalOperationAccounting for RefusedSopAccounting {
    fn admission_guard(&self) -> Result<zeroclaw_goal::accounting::GoalOperationGuard> {
        panic!("refused SOP call has no admitted operation")
    }
    async fn begin_dispatch(&self) -> Result<zeroclaw_goal::task::GoalDispatchStart> {
        panic!("refused SOP call must not enter dispatch")
    }
    async fn release_unstarted(&self) -> Result<()> {
        panic!("refused SOP call never admitted")
    }
    async fn admit(&self, _: zeroclaw_goal::accounting::GoalOperationRequest) -> Result<()> {
        panic!("ordinary refusal precedes Goal accounting admission")
    }
    async fn settle(&self, _: zeroclaw_goal::accounting::GoalOperationSettlement) -> Result<()> {
        panic!("refused live SOP call has no attempt to settle")
    }
    async fn pricing_complete(&self) -> Result<bool> {
        Ok(true)
    }
}

#[tokio::test]
async fn goal_settlement_live_sop_refusal_stops_same_and_reassembled_steps_and_queue() {
    use crate::agent::cost::{TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext};
    use crate::observability::noop::NoopObserver;
    use crate::sop::step_contract::StepFailure;
    use std::collections::HashSet;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;
    use zeroclaw_goal::accounting::{GOAL_OPERATION_ACCOUNTING, GoalOrdinarySpendRefusal};

    for reassembled in [false, true] {
        for failure_policy in [StepFailure::Retry { max: 2 }, StepFailure::Goto { step: 2 }] {
            for terminal_write_failure in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let tracker = Arc::new(
                    crate::cost::CostTracker::new(
                        zeroclaw_config::schema::CostConfig {
                            enabled: true,
                            daily_limit_usd: 1.0,
                            monthly_limit_usd: 100.0,
                            ..Default::default()
                        },
                        directory.path(),
                    )
                    .unwrap(),
                );
                tracker
                    .record_usage(crate::cost::types::TokenUsage::new(
                        "test/model",
                        1_000_000,
                        0,
                        0,
                        2.0,
                        0.0,
                        0.0,
                    ))
                    .unwrap();
                let cost = ToolLoopCostTrackingContext::new(
                    tracker,
                    Arc::new(crate::agent::cost::ModelProviderPricing::new()),
                );
                let sop_store: Arc<dyn crate::sop::SopRunStore> = if terminal_write_failure {
                    Arc::new(crate::sop::engine::tests::FailFirstFinishStore::new())
                } else {
                    Arc::new(crate::sop::store::InMemoryRunStore::new())
                };
                let (engine, run_id, mut action) = start_single_step_with_store(
                    reassembled.then_some("stepper"),
                    None,
                    Some(sop_store.clone()),
                );
                {
                    let mut guard = engine.lock().unwrap();
                    let mut sop = guard.sops()[0].clone();
                    sop.steps[0].on_failure = failure_policy.clone();
                    sop.steps.push(crate::sop::SopStep {
                        number: 2,
                        title: "must not run".into(),
                        ..Default::default()
                    });
                    guard.set_sops_for_test(vec![sop]);
                }
                if let crate::sop::SopRunAction::ExecuteStep { step, .. } = &mut action {
                    step.on_failure = failure_policy.clone();
                }
                let (later_engine, later_id, later_action) =
                    start_single_step_with_capability(None, None);
                let queued = vec![
                    crate::sop::executor::QueuedSopAction {
                        engine: engine.clone(),
                        audit: None,
                        action,
                    },
                    crate::sop::executor::QueuedSopAction {
                        engine: later_engine.clone(),
                        audit: None,
                        action: later_action.clone(),
                    },
                    crate::sop::executor::QueuedSopAction {
                        engine: later_engine.clone(),
                        audit: None,
                        action: later_action,
                    },
                ];
                let parent_requests = Arc::new(std::sync::Mutex::new(Vec::new()));
                let child_requests = Arc::new(std::sync::Mutex::new(Vec::new()));
                let provider = CaptureProvider {
                    requests: parent_requests.clone(),
                    metered_text: false,
                };
                let config = zeroclaw_config::schema::Config::default();
                let handle = SopStepReassembly {
                    config: &config,
                    live_config: None,
                    memory_owner: None,
                    capabilities: None,
                };
                let mut cache = std::collections::HashMap::new();
                if reassembled {
                    cache.insert(
                        "stepper".to_owned(),
                        seeded_owned(
                            child_requests.clone(),
                            Vec::new(),
                            HashSet::new(),
                            Vec::new(),
                            None,
                        ),
                    );
                }
                let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
                let mut history = vec![ChatMessage::user("completed parent prefix")];
                let mut crumb = false;
                let control_plane =
                    crate::control_plane::ControlPlaneHandle::open(directory.path()).unwrap();
                let root = crate::goal_accounting::GoalForegroundContext::new_root(
                    zeroclaw_goal::GoalExecutionScope::new("goal-sop", "matrix_goal-sop", 1)
                        .unwrap(),
                    control_plane,
                    CancellationToken::new(),
                    Some(tokio::time::Instant::now() + Duration::from_secs(60)),
                );
                let error = GOAL_OPERATION_ACCOUNTING
                    .scope(
                        Some(Arc::new(RefusedSopAccounting)
                            as Arc<
                                dyn zeroclaw_goal::accounting::GoalOperationAccounting,
                            >),
                        root.scope(
                            TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                                Some(cost),
                                drive_live_sop_actions(
                                    queued
                                        .into_iter()
                                        .map(|action| {
                                            Box::new(action)
                                                as crate::ports::sop::BoxedLiveSopAction
                                        })
                                        .collect(),
                                    &mut history,
                                    &mut crumb,
                                    &provider,
                                    "capture",
                                    "capture-model",
                                    "capture-model",
                                    None,
                                    &tools,
                                    &NoopObserver,
                                    true,
                                    false,
                                    None,
                                    None,
                                    &zeroclaw_config::schema::MultimodalConfig::default(),
                                    None,
                                    5,
                                    None,
                                    &[],
                                    &[],
                                    None,
                                    None,
                                    &zeroclaw_config::schema::PacingConfig::default(),
                                    false,
                                    false,
                                    30_000,
                                    zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(
                                        100_000,
                                    ),
                                    None,
                                    &LoopKnobs::default(),
                                    "matrix",
                                    None,
                                    &zeroclaw_api::ingress::Transport::Channel {
                                        kind: "matrix".into(),
                                        alias: "matrix".into(),
                                    },
                                    None,
                                    None,
                                    None,
                                    None,
                                    None,
                                    None,
                                    None,
                                    None,
                                    Some("main"),
                                    None,
                                    Some(handle),
                                    None,
                                    &mut cache,
                                ),
                            ),
                        ),
                    )
                    .await
                    .unwrap_err();
                assert_eq!(
                    zeroclaw_api::turn_stop::turn_stop(&error).unwrap().code,
                    zeroclaw_api::turn_stop::TurnStopCode::BudgetExhausted
                );
                let proofs: Vec<_> = error
                    .chain()
                    .filter_map(|source| source.downcast_ref::<GoalOrdinarySpendRefusal>())
                    .map(GoalOrdinarySpendRefusal::clean_tool_phase)
                    .collect();
                // Admission and the enclosing tool phase both saw no work.
                // A failed SOP terminal write prepends a negative proof.
                assert_eq!(
                    proofs,
                    if terminal_write_failure {
                        vec![false, true, true]
                    } else {
                        vec![true, true]
                    }
                );
                assert!(parent_requests.lock().unwrap().is_empty());
                assert!(child_requests.lock().unwrap().is_empty());
                if terminal_write_failure {
                    assert!(
                        format!("{error:#}")
                            .contains("injected first terminal persistence failure")
                    );
                    assert!(
                        engine
                            .lock()
                            .unwrap()
                            .has_pending_orphan_settlement(&run_id)
                    );
                    assert_eq!(
                        engine.lock().unwrap().get_run(&run_id).unwrap().status,
                        crate::sop::SopRunStatus::Running
                    );
                    assert_eq!(sop_store.claim_counts("cross-agent").unwrap(), (1, 1));
                    assert!(
                        !engine
                            .lock()
                            .unwrap()
                            .run_events(&run_id)
                            .unwrap()
                            .iter()
                            .any(|event| event.kind == "run_goal_operation_stopped")
                    );
                    assert_eq!(
                        engine
                            .lock()
                            .unwrap()
                            .run_maintenance_tick()
                            .settled_orphaned_runs,
                        1
                    );
                }
                assert_eq!(
                    engine.lock().unwrap().get_run(&run_id).unwrap().status,
                    crate::sop::SopRunStatus::Failed
                );
                assert_eq!(sop_store.claim_counts("cross-agent").unwrap(), (0, 0));
                assert!(
                    !engine
                        .lock()
                        .unwrap()
                        .has_pending_orphan_settlement(&run_id)
                );
                assert!(parent_requests.lock().unwrap().is_empty());
                assert!(child_requests.lock().unwrap().is_empty());
                assert_eq!(
                    later_engine
                        .lock()
                        .unwrap()
                        .get_run(&later_id)
                        .unwrap()
                        .status,
                    crate::sop::SopRunStatus::Cancelled
                );
                assert_eq!(history[0].content, "completed parent prefix");
                assert_eq!(
                    engine
                        .lock()
                        .unwrap()
                        .run_events(&run_id)
                        .unwrap()
                        .iter()
                        .filter(|event| event.kind == "run_goal_operation_stopped")
                        .count(),
                    1
                );
                assert_eq!(
                    later_engine
                        .lock()
                        .unwrap()
                        .run_events(&later_id)
                        .unwrap()
                        .iter()
                        .filter(|event| event.kind == "run_goal_operation_stopped")
                        .count(),
                    1
                );
            }
        }
    }
}

// ── Cross-agent steps inside a turn built from supplied capabilities ──

/// A config with one step agent, `stepper`, whose configured provider
/// endpoint is unroutable: a step that fell back to config-backed sources
/// could not reach a provider.
fn stepper_config(root: &std::path::Path) -> zeroclaw_config::schema::Config {
    use zeroclaw_config::schema::{
        AliasedAgentConfig, Config, ModelProviderConfig, OllamaModelProviderConfig,
        RiskProfileConfig,
    };
    let mut config = Config {
        data_dir: root.join("data"),
        config_path: root.join("config.toml"),
        ..Config::default()
    };
    config
        .risk_profiles
        .insert("stepper".to_string(), RiskProfileConfig::default());
    config.providers.models.ollama.insert(
        "p".to_string(),
        OllamaModelProviderConfig {
            base: ModelProviderConfig {
                model: Some("step-model".to_string()),
                uri: Some("http://127.0.0.1:9".to_string()),
                timeout_secs: Some(1),
                ..ModelProviderConfig::default()
            },
            ..OllamaModelProviderConfig::default()
        },
    );
    config.agents.insert(
        "stepper".to_string(),
        AliasedAgentConfig {
            enabled: true,
            model_provider: "ollama.p".into(),
            risk_profile: "stepper".into(),
            ..AliasedAgentConfig::default()
        },
    );
    config
}

async fn drive_cross_agent_step_with(
    bound: &crate::composition::BoundCapabilities,
) -> crate::sop::types::SopStepResult {
    let (engine, run_id, action) = start_single_cross_agent_step("stepper");
    let tmp = tempfile::TempDir::new().unwrap();
    let config = stepper_config(tmp.path());
    let handle = SopStepReassembly {
        config: &config,
        live_config: None,
        capabilities: Some(bound),
        memory_owner: None,
    };
    let parent_provider = TextProvider;
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history = vec![ChatMessage::system("parent system prompt")];
    let mut exec_cache = std::collections::HashMap::new();
    drive_step(
        Arc::clone(&engine),
        action,
        &parent_provider,
        &parent_tools,
        &crate::observability::NoopObserver {},
        &mut history,
        None,
        None,
        None,
        Some("outer"),
        Some(handle),
        None,
        &mut exec_cache,
    )
    .await;
    step1_result(&engine, &run_id)
}

/// A single same-agent step (no step agent) whose body carries an image.
fn start_single_same_agent_step(
    body: &str,
) -> (
    Arc<std::sync::Mutex<crate::sop::SopEngine>>,
    String,
    crate::sop::types::SopRunAction,
) {
    use crate::sop::types::{
        Sop, SopEvent, SopExecutionMode, SopPriority, SopRunAction, SopStep, SopTrigger,
        SopTriggerSource,
    };
    use zeroclaw_config::schema::SopConfig;

    let sop = Sop {
        name: "same-agent".to_string(),
        description: "x".to_string(),
        version: "0.1.0".to_string(),
        priority: SopPriority::Normal,
        execution_mode: SopExecutionMode::Auto,
        triggers: vec![SopTrigger::Manual],
        steps: vec![SopStep {
            number: 1,
            title: "look".to_string(),
            body: body.to_string(),
            agent: None,
            ..SopStep::default()
        }],
        cooldown_secs: 0,
        max_concurrent: 1,
        location: None,
        deterministic: false,
        admission_policy: Default::default(),
        max_pending_approvals: 0,
        agent: None,
        decision: None,
    };
    crate::install_default_ports();
    let mut engine = crate::sop::SopEngine::new(SopConfig::default());
    engine.set_sops_for_test(vec![sop]);
    let event = SopEvent {
        source: SopTriggerSource::Manual,
        topic: None,
        payload: None,
        timestamp: "2026-07-16T00:00:00Z".to_string(),
    };
    let action = engine.start_run("same-agent", event).expect("run starts");
    let run_id = match &action {
        SopRunAction::ExecuteStep { run_id, step, .. } => {
            assert_eq!(step.agent, None, "the step stays on the current agent");
            run_id.clone()
        }
        other => panic!("expected ExecuteStep, got {other:?}"),
    };
    (Arc::new(std::sync::Mutex::new(engine)), run_id, action)
}

/// A same-agent SOP step queued by a loop that carries a capability
/// binding but no SOP reassembly (the shape of an agentic delegate's loop)
/// runs its nested loop on that binding. The step's image resolves its
/// vision route through the binding's source, for its principal, and the
/// configured route is never contacted: the counting endpoint behind it
/// sees zero connections, whether the source refuses the route or serves
/// it.
#[tokio::test]
async fn a_same_agent_step_in_a_bound_loop_routes_vision_through_the_binding() {
    use crate::composition::test_support::{
        IMAGE_TURN, VISION_REFUSAL, VISION_REPLY, VisionRouteProviders,
        capabilities_with_providers, counting_endpoint,
    };

    let principal =
        zeroclaw_api::principal::PrincipalId::for_oidc("https://issuer.example", "subject-ss");
    for refuse in [true, false] {
        let endpoint = counting_endpoint().await;
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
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
        let bound = crate::composition::BoundCapabilities {
            capabilities: capabilities_with_providers(Arc::clone(&providers) as _),
            principal: Some(principal.clone()),
        };
        let (engine, run_id, action) = start_single_same_agent_step(IMAGE_TURN);
        let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![ChatMessage::system("helper system prompt")];
        let mut exec_cache = std::collections::HashMap::new();

        drive_step_full(
            Arc::clone(&engine),
            action,
            &TextProvider,
            &parent_tools,
            &crate::observability::NoopObserver {},
            &mut history,
            None,
            None,
            None,
            Some("helper"),
            // An agentic delegate's loop: no SOP reassembly...
            None,
            None,
            &mut exec_cache,
            Some(&config),
            &config.multimodal,
            // ...but a capability binding.
            Some(&bound),
        )
        .await;

        let result = step1_result(&engine, &run_id);
        if refuse {
            assert_eq!(
                result.status,
                crate::sop::types::SopStepStatus::Failed,
                "{result:?}"
            );
            assert!(
                result.output.contains(VISION_REFUSAL),
                "the source's refusal fails the step: {result:?}"
            );
        } else {
            assert_eq!(
                result.status,
                crate::sop::types::SopStepStatus::Completed,
                "{result:?}"
            );
            assert!(result.output.contains(VISION_REPLY), "{result:?}");
        }
        let vision = providers.vision.lock();
        assert!(
            !vision.is_empty(),
            "the vision route is asked of the binding's source"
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

/// The step agent is re-assembled through the turn's supplied sources and
/// resolved for the turn's principal, not from config.
#[tokio::test]
async fn cross_agent_step_reassembles_through_the_turns_supplied_capabilities() {
    use crate::composition::test_support::{
        NoTools, RecordingMemory, RecordingProviders, STUB_REPLY, recording_capabilities,
    };
    let providers = Arc::new(RecordingProviders::default());
    let memory = Arc::new(RecordingMemory::default());
    let principal =
        zeroclaw_api::principal::PrincipalId::for_oidc("https://issuer.example", "subject-sop");
    let bound = crate::composition::BoundCapabilities {
        capabilities: recording_capabilities(
            Arc::clone(&providers),
            Arc::clone(&memory),
            Arc::new(NoTools),
        ),
        principal: Some(principal.clone()),
    };

    let result = drive_cross_agent_step_with(&bound).await;

    assert_eq!(
        result.status,
        crate::sop::types::SopStepStatus::Completed,
        "{result:?}"
    );
    assert!(result.output.contains(STUB_REPLY), "{result:?}");
    let seen = providers.seen.lock();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].agent_alias, "stepper");
    assert_eq!(seen[0].provider_ref.as_deref(), Some("ollama.p"));
    assert_eq!(seen[0].principal, Some(principal));
    assert!(memory.agents.lock().iter().any(|alias| alias == "stepper"));
}

/// A source that refuses the step agent fails the step with its refusal;
/// the configured provider is never tried in its place.
#[tokio::test]
async fn a_refusing_source_fails_the_cross_agent_step() {
    use crate::composition::test_support::{
        NoTools, REFUSAL, RecordingMemory, RecordingProviders, RefusingProviders,
        recording_capabilities,
    };
    let bound = crate::composition::BoundCapabilities {
        capabilities: crate::composition::RuntimeCapabilities {
            providers: Arc::new(RefusingProviders),
            ..recording_capabilities(
                Arc::new(RecordingProviders::default()),
                Arc::new(RecordingMemory::default()),
                Arc::new(NoTools),
            )
        },
        principal: None,
    };

    let result = drive_cross_agent_step_with(&bound).await;

    assert_eq!(
        result.status,
        crate::sop::types::SopStepStatus::Failed,
        "{result:?}"
    );
    assert!(result.output.contains(REFUSAL), "{result:?}");
}

// ── Blocker regressions: the REAL nested loop with distinct providers ────

const PARENT_MARKER: &str = "PARENT-ONLY-SECRET-7f3a";

#[tokio::test]
async fn managed_unnamed_live_sop_step_admits_the_executing_agent() {
    struct AdmissionObserver(crate::live_config_authority::AgentLifecycleCoordinator);
    impl crate::observability::Observer for AdmissionObserver {
        fn record_event(&self, event: &crate::observability::ObserverEvent) {
            if matches!(
                event,
                crate::observability::ObserverEvent::LlmRequest { .. }
            ) {
                assert_eq!(self.0.active_turn_count("alpha"), 0);
                assert_eq!(self.0.active_turn_count("zeta"), 1);
                assert!(self.0.begin_delete("zeta").is_err());
            }
        }
        fn record_metric(&self, _: &zeroclaw_api::observability_traits::ObserverMetric) {}
        fn name(&self) -> &str {
            "admission-observer"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }
    let mut config = zeroclaw_config::schema::Config::default();
    config.agents.insert("alpha".into(), Default::default());
    config.agents.insert("zeta".into(), Default::default());
    let authority = crate::LiveConfigAuthority::new(config);
    let lifecycle = authority.agent_lifecycle();
    let (engine, run_id, action) =
        start_single_step_with_capability(None, Some(authority.execution_capability()));
    let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history = vec![ChatMessage::system("test")];
    let mut cache = std::collections::HashMap::new();
    drive_step(
        engine.clone(),
        action,
        &TextProvider,
        &tools,
        &AdmissionObserver(lifecycle.clone()),
        &mut history,
        None,
        None,
        None,
        Some("zeta"),
        None,
        None,
        &mut cache,
    )
    .await;
    assert_eq!(
        step1_result(&engine, &run_id).status,
        crate::sop::types::SopStepStatus::Completed
    );
    assert!(lifecycle.begin_delete("zeta").is_ok());
}

/// Cross-agent steps run on an isolated child transcript: the parent
/// history (distinct provider, marker message) never reaches the child
/// provider; the child sees its own system prompt + the step context; the
/// parent transcript gains the step context and the child's final output
/// only.
#[tokio::test]
async fn cross_agent_step_never_sends_parent_history_to_child_provider() {
    let (engine, run_id, action) = start_single_cross_agent_step("stepper");
    let config = zeroclaw_config::schema::Config::default();
    let handle = SopStepReassembly {
        config: &config,
        live_config: None,
        memory_owner: None,
        capabilities: None,
    };

    let requests: Arc<std::sync::Mutex<Vec<CapturedRequest>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut exec_cache = std::collections::HashMap::new();
    exec_cache.insert(
        "stepper".to_string(),
        seeded_owned(
            Arc::clone(&requests),
            Vec::new(),
            std::collections::HashSet::new(),
            Vec::new(),
            Some(0.42),
        ),
    );

    let parent_provider = TextProvider;
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history = vec![
        ChatMessage::system("parent system prompt"),
        ChatMessage::user(PARENT_MARKER.to_string()),
    ];
    let mut new_out: Vec<ChatMessage> = Vec::new();

    drive_step(
        Arc::clone(&engine),
        action,
        &parent_provider,
        &parent_tools,
        &crate::observability::NoopObserver {},
        &mut history,
        None,
        None,
        Some(&mut new_out),
        Some("outer"),
        Some(handle),
        None,
        &mut exec_cache,
    )
    .await;

    // The child provider received at least one request, and NO request
    // contained the parent-only marker or the parent system prompt.
    let captured = requests.lock().expect("capture lock");
    assert!(
        !captured.is_empty(),
        "the seeded child provider must have run the step"
    );
    for (messages, _tools, temperature, ..) in captured.iter() {
        assert!(
            messages.iter().all(|m| !m.content.contains(PARENT_MARKER)
                && !m.content.contains("parent system prompt")),
            "parent-only history must never reach the child provider: {messages:?}"
        );
        // The child transcript is its OWN system prompt + the step context.
        assert_eq!(messages.first().map(|m| m.role.as_str()), Some("system"));
        assert_eq!(messages.last().map(|m| m.role.as_str()), Some("user"));
        // The child runs with the step agent's own configured temperature,
        // not the parent turn's (None here).
        assert_eq!(*temperature, Some(0.42));
    }
    drop(captured);

    // Parent transcript: step context + the child's FINAL output only —
    // no child system prompt, no intermediate child chatter.
    assert!(
        history
            .iter()
            .all(|m| !m.content.contains("You are") || m.role == "system"),
        "no child system prompt may leak into the parent transcript"
    );
    assert_eq!(
        history
            .last()
            .map(|m| (m.role.as_str(), m.content.as_str())),
        Some(("assistant", "child-done")),
        "the child's final output flows back into the parent transcript"
    );
    assert_eq!(
        new_out.last().map(|m| m.content.as_str()),
        Some("child-done"),
        "the final output is captured for persistence too"
    );

    let result = step1_result(&engine, &run_id);
    assert_eq!(result.status, crate::sop::types::SopStepStatus::Completed);
    assert_eq!(result.output, "child-done");
    assert_eq!(result.effective_agent.as_deref(), Some("stepper"));
}

/// The parent turn's scoped prompt variants never reach a cross-agent step.
#[tokio::test]
async fn cross_agent_step_ignores_parent_tool_protocol_prompts() {
    let (engine, run_id, action) = start_single_cross_agent_step("stepper");
    let config = zeroclaw_config::schema::Config::default();
    let handle = SopStepReassembly {
        config: &config,
        live_config: None,
        capabilities: None,
        memory_owner: None,
    };
    let requests: Arc<std::sync::Mutex<Vec<CapturedRequest>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut exec_cache = std::collections::HashMap::new();
    exec_cache.insert(
        "stepper".to_string(),
        seeded_owned(
            Arc::clone(&requests),
            Vec::new(),
            std::collections::HashSet::new(),
            Vec::new(),
            None,
        ),
    );
    let parent_provider = TextProvider;
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history = vec![ChatMessage::system("parent system prompt")];
    let parent_prompt = "PARENT_IDENTITY\n\n## Tools\n\nPARENT_TOOLS\n\n## Safety\n\nrules";
    let prompts = Arc::new(ToolProtocolPrompts::with_max_chars(
        parent_prompt.to_string(),
        parent_prompt.to_string(),
        64_000,
    ));

    scope_tool_protocol_prompts(
        prompts,
        drive_step(
            Arc::clone(&engine),
            action,
            &parent_provider,
            &parent_tools,
            &crate::observability::NoopObserver {},
            &mut history,
            None,
            None,
            None,
            Some("outer"),
            Some(handle),
            None,
            &mut exec_cache,
        ),
    )
    .await;

    let captured = requests.lock().expect("capture lock");
    assert!(!captured.is_empty(), "the child provider must have run");
    for (messages, _tools, _temperature, ..) in captured.iter() {
        assert!(
            messages
                .iter()
                .all(|m| !m.content.contains("PARENT_IDENTITY")
                    && !m.content.contains("PARENT_TOOLS")),
            "parent prompt content reached the child provider: {messages:?}"
        );
    }
    drop(captured);
    assert_eq!(
        step1_result(&engine, &run_id).status,
        crate::sop::types::SopStepStatus::Completed
    );
}

struct SopPromptProbe {
    name: &'static str,
    description: &'static str,
    parameter: &'static str,
    calls: Arc<AtomicUsize>,
}

::zeroclaw_api::mock_tool_attribution!(SopPromptProbe);

#[async_trait::async_trait]
impl crate::tools::Tool for SopPromptProbe {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.description
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {(self.parameter): {"type": "string"}}
        })
    }

    async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(crate::tools::ToolResult::ok("fixture"))
    }
}

#[tokio::test]
async fn goal_restricted_nested_step_filters_prompt() {
    use crate::goal_accounting::{
        GoalForegroundContext, ModelProviderGoalUsagePricer, RuntimeGoalOperationAccountingFactory,
    };
    use crate::security::channel_restriction::with_inherited_channel_tool_restriction;
    use zeroclaw_goal::accounting::{GOAL_OPERATION_ACCOUNTING, GoalOperationAccountingFactory};

    let directory = tempfile::tempdir().unwrap();
    let mut config = zeroclaw_config::schema::Config {
        data_dir: directory.path().join("data"),
        config_path: directory.path().join("config.toml"),
        ..Default::default()
    };
    config.channels.restricted_channels_allow_detached_work = true;
    let control_plane = crate::control_plane::ControlPlaneHandle::open(directory.path()).unwrap();
    let scope = zeroclaw_goal::GoalExecutionScope::new("h6-sop", "h6-matrix-session", 1).unwrap();
    let store = control_plane.goal_store().unwrap();
    let task = crate::control_plane::TaskRecord {
        id: scope.task_id().into(),
        kind: crate::control_plane::TaskKind::Goal,
        agent: "outer".into(),
        status: crate::control_plane::TaskStatus::Running,
        owner_pid: std::process::id(),
        owner_boot_id: control_plane.boot_id.clone(),
        heartbeat_at: None,
        depth: 0,
        parent_id: None,
        originator_route: None,
        originator_chain: Vec::new(),
        delivered: false,
        idem_key: None,
        principal_id: None,
        session_id: Some(scope.session_id().into()),
        execution_epoch: scope.execution_epoch(),
        started_at: chrono::Utc::now().to_rfc3339(),
        finished_at: None,
    };
    let goal = zeroclaw_goal::GoalTaskRecord {
        task_id: task.id.clone(),
        objective: "verify the nested step's tool prompt".into(),
        ..Default::default()
    };
    assert_eq!(
        store
            .create_or_replace_session_goal(task, goal)
            .await
            .unwrap(),
        zeroclaw_goal::GoalTransitionResult::Applied
    );
    let tracker = Arc::new(
        crate::cost::CostTracker::new(
            zeroclaw_config::schema::CostConfig {
                enabled: false,
                ..Default::default()
            },
            directory.path(),
        )
        .unwrap(),
    );
    let pricer = Arc::new(ModelProviderGoalUsagePricer::new(Arc::new(
        std::collections::HashMap::from([(
            "capture".into(),
            std::collections::HashMap::from([
                ("capture-model.input".into(), 1.0),
                ("capture-model.output".into(), 2.0),
            ]),
        )]),
    )));
    let accountant =
        RuntimeGoalOperationAccountingFactory::new(Arc::clone(&store), tracker, "outer", pricer)
            .unwrap()
            .for_scope(scope.clone());
    let root = GoalForegroundContext::new_root(
        scope,
        control_plane,
        tokio_util::sync::CancellationToken::new(),
        Some(tokio::time::Instant::now() + std::time::Duration::from_secs(60)),
    );
    let allowed_calls = Arc::new(AtomicUsize::new(0));
    let excluded_calls = Arc::new(AtomicUsize::new(0));
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());

    for restricted in [false, true] {
        let (engine, run_id, action) = start_single_cross_agent_step("stepper");
        let handle = SopStepReassembly {
            config: &config,
            live_config: None,
            memory_owner: None,
            capabilities: None,
        };
        let requests: Arc<std::sync::Mutex<Vec<CapturedRequest>>> = Arc::default();
        let mut owned = seeded_owned(
            Arc::clone(&requests),
            vec![
                Box::new(SopPromptProbe {
                    name: "h6_sop_allowed",
                    description: "H6 SOP allowed description",
                    parameter: "h6_sop_allowed_arg",
                    calls: Arc::clone(&allowed_calls),
                }),
                Box::new(SopPromptProbe {
                    name: "h6_sop_excluded",
                    description: "H6 SOP excluded description",
                    parameter: "h6_sop_excluded_arg",
                    calls: Arc::clone(&excluded_calls),
                }),
            ],
            Default::default(),
            Vec::new(),
            None,
        );
        owned.agent.resolved.strict_tool_parsing = false;
        owned.agent.resolved.compact_context = false;
        owned.agent.resolved.max_system_prompt_chars = 0;
        owned.model_provider = Box::new(CaptureProvider {
            requests: Arc::clone(&requests),
            metered_text: true,
        });
        let mut cache = std::collections::HashMap::from([("stepper".to_string(), owned)]);
        let mut history = vec![ChatMessage::user("parent-only transcript")];
        // The channel already admitted sop_execute by allowing detached work;
        // it passes only these names to the live driver in that case.
        let restriction = restricted.then(|| Arc::from([" H6_SOP_EXCLUDED ".to_string()]));
        GOAL_OPERATION_ACCOUNTING
            .scope(
                Some(Arc::clone(&accountant)),
                root.scope(with_inherited_channel_tool_restriction(
                    restriction,
                    drive_step(
                        Arc::clone(&engine),
                        action,
                        &TextProvider,
                        &parent_tools,
                        &crate::observability::NoopObserver {},
                        &mut history,
                        None,
                        None,
                        None,
                        Some("outer"),
                        Some(handle),
                        None,
                        &mut cache,
                    ),
                )),
            )
            .await;

        let usage_state = store
            .get_goal_task(root.scope_identity().task_id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            usage_state.accounting_state,
            zeroclaw_goal::GoalAccountingState::Complete
        );
        assert!(usage_state.pending_call_id.is_none());
        let step = step1_result(&engine, &run_id);
        assert_eq!(
            step.status,
            crate::sop::types::SopStepStatus::Completed,
            "{step:?}"
        );
        assert_eq!(step.effective_agent.as_deref(), Some("stepper"));
        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), 1, "one metered step attempt");
        let (messages, specs, ..) = &captured[0];
        assert!(specs.is_empty(), "this fixture uses the text tool protocol");
        let system = &messages
            .iter()
            .find(|m| m.role == "system")
            .unwrap()
            .content;
        assert!(system.contains("- **h6_sop_allowed**: H6 SOP allowed description"));
        assert!(system.contains("h6_sop_allowed_arg"));
        for marker in [
            "- **h6_sop_excluded**:",
            "H6 SOP excluded description",
            "h6_sop_excluded_arg",
        ] {
            assert_eq!(
                system.contains(marker),
                !restricted,
                "restricted={restricted}: unexpected exposure for {marker}"
            );
        }
        assert_eq!(allowed_calls.load(Ordering::SeqCst), 0);
        assert_eq!(excluded_calls.load(Ordering::SeqCst), 0);
    }
}

/// The child registry and the child's own `tool_filter_groups` govern the
/// tool specs the nested loop offers the child provider — through the
/// loop's final filters, not just at assembly.
#[tokio::test]
async fn cross_agent_step_offers_child_tools_filtered_by_child_profile() {
    use zeroclaw_config::schema::{ToolFilterGroup, ToolFilterGroupMode};

    let (engine, run_id, action) = start_single_cross_agent_step("stepper");
    let config = zeroclaw_config::schema::Config::default();
    let handle = SopStepReassembly {
        config: &config,
        live_config: None,
        memory_owner: None,
        capabilities: None,
    };

    let requests: Arc<std::sync::Mutex<Vec<CapturedRequest>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    // Child registry: one plain tool and two MCP-origin tools; the child
    // profile's filter group admits only `srv__allowed`, so the child's
    // OWN policy must drop `srv__blocked` inside the nested loop.
    let tools: Vec<Box<dyn crate::tools::Tool>> = vec![
        Box::new(NamedTool("plain_tool")),
        Box::new(NamedTool("srv__allowed")),
        Box::new(NamedTool("srv__blocked")),
    ];
    let mcp_names: std::collections::HashSet<String> =
        ["srv__allowed".to_string(), "srv__blocked".to_string()]
            .into_iter()
            .collect();
    let groups = vec![ToolFilterGroup {
        mode: ToolFilterGroupMode::Always,
        tools: vec!["srv__allowed".to_string()],
        keywords: Vec::new(),
    }];
    let mut exec_cache = std::collections::HashMap::new();
    exec_cache.insert(
        "stepper".to_string(),
        seeded_owned(Arc::clone(&requests), tools, mcp_names, groups, None),
    );

    let parent_provider = TextProvider;
    // Parent scope carries a sensitive tool the child must never be offered.
    let shell_calls = Arc::new(AtomicUsize::new(0));
    let parent_tools =
        crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(ShellProbe {
            calls: Arc::clone(&shell_calls),
        })]);
    let mut history: Vec<ChatMessage> = Vec::new();

    drive_step(
        Arc::clone(&engine),
        action,
        &parent_provider,
        &parent_tools,
        &crate::observability::NoopObserver {},
        &mut history,
        None,
        None,
        None,
        Some("outer"),
        Some(handle),
        None,
        &mut exec_cache,
    )
    .await;

    let captured = requests.lock().expect("capture lock");
    assert!(!captured.is_empty(), "the child provider must have run");
    let (_msgs, offered, _temp, ..) = &captured[0];
    assert!(
        offered.contains(&"plain_tool".to_string())
            && offered.contains(&"srv__allowed".to_string()),
        "the child's own admitted tools are offered: {offered:?}"
    );
    assert!(
        !offered.contains(&"srv__blocked".to_string()),
        "the child profile's filter groups must gate the offered specs: {offered:?}"
    );
    assert!(
        !offered.contains(&"shell".to_string()),
        "the parent's tools must never be offered to the child: {offered:?}"
    );
    assert!(
        !offered.iter().any(|t| t.starts_with("sop_")),
        "the SOP recursion guard applies to the child too: {offered:?}"
    );
    drop(captured);

    assert_eq!(
        shell_calls.load(Ordering::SeqCst),
        0,
        "the parent's sensitive tool must never execute during a cross-agent step"
    );
    assert_eq!(
        step1_result(&engine, &run_id).status,
        crate::sop::types::SopStepStatus::Completed
    );
}

/// Audit identity: nested-loop records stamp the step agent as the acting
/// identity and the delegating agent as the parent correlation; the SOP
/// step result names the effective agent.
#[tokio::test]
async fn cross_agent_step_stamps_effective_identity_with_parent_correlation() {
    let (engine, run_id, action) = start_single_cross_agent_step("stepper");
    let config = zeroclaw_config::schema::Config::default();
    let handle = SopStepReassembly {
        config: &config,
        live_config: None,
        memory_owner: None,
        capabilities: None,
    };

    let requests: Arc<std::sync::Mutex<Vec<CapturedRequest>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut exec_cache = std::collections::HashMap::new();
    exec_cache.insert(
        "stepper".to_string(),
        seeded_owned(
            Arc::clone(&requests),
            Vec::new(),
            std::collections::HashSet::new(),
            Vec::new(),
            None,
        ),
    );

    let observer = IdentityCapture::default();
    let parent_provider = TextProvider;
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history: Vec<ChatMessage> = Vec::new();

    drive_step(
        Arc::clone(&engine),
        action,
        &parent_provider,
        &parent_tools,
        &observer,
        &mut history,
        None,
        None,
        None,
        Some("outer"),
        Some(handle),
        None,
        &mut exec_cache,
    )
    .await;

    let pairs = observer.pairs.lock().expect("pairs lock");
    assert!(
        pairs
            .iter()
            .any(|(alias, parent)| alias.as_deref() == Some("stepper")
                && parent.as_deref() == Some("outer")),
        "nested records must stamp the effective agent with parent correlation: {pairs:?}"
    );
    drop(pairs);

    assert_eq!(
        step1_result(&engine, &run_id).effective_agent.as_deref(),
        Some("stepper"),
        "the SOP audit record names the acting authority"
    );
}

/// Calls `cron_add` once, without `delivery`, then ends the turn.
struct CronAddProvider(AtomicUsize);

impl ::zeroclaw_api::attribution::Attributable for CronAddProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "CronAddProvider"
    }
}

#[async_trait::async_trait]
impl ModelProvider for CronAddProvider {
    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<String> {
        Ok("done".into())
    }

    async fn chat(
        &self,
        _request: zeroclaw_api::model_provider::ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<ChatResponse> {
        let first = self.0.fetch_add(1, Ordering::SeqCst) == 0;
        Ok(ChatResponse {
            text: Some(if first { "" } else { "done" }.to_string()),
            tool_calls: first
                .then(|| ToolCall {
                    id: "c1".into(),
                    name: "cron_add".into(),
                    arguments: r#"{"job_type":"agent","prompt":"check the inbox"}"#.into(),
                    extra_content: None,
                })
                .into_iter()
                .collect(),
            usage: None,
            reasoning_content: None,
        })
    }
}

/// Records the arguments that reach `cron_add`.
struct CronAddProbe(Arc<std::sync::Mutex<Vec<serde_json::Value>>>);

::zeroclaw_api::tool_attribution!(CronAddProbe, ::zeroclaw_api::attribution::ToolKind::Plugin);

#[async_trait::async_trait]
impl crate::tools::Tool for CronAddProbe {
    fn name(&self) -> &str {
        "cron_add"
    }
    fn description(&self) -> &str {
        "cron_add"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(&self, args: serde_json::Value) -> Result<crate::tools::ToolResult> {
        self.0.lock().expect("args lock").push(args);
        Ok(crate::tools::ToolResult {
            success: true,
            output: "scheduled".to_string().into(),
            error: None,
        })
    }
}

/// A step's cron job announces to the conversation that started the turn,
/// also when the turn's approvals go to another channel.
#[tokio::test]
async fn step_cron_delivery_names_the_channel_the_turn_came_from() {
    crate::install_default_ports();
    let (engine, _run_id, action) = start_single_cross_agent_step("outer");
    let config = zeroclaw_config::schema::Config::default();
    let queued = crate::sop::executor::QueuedSopAction {
        engine,
        audit: None,
        action,
    };
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
        CronAddProbe(Arc::clone(&recorded)),
    )]);
    let approver = crate::agent::agent::routed_approval_channel(
        Arc::default(),
        zeroclaw_config::autonomy::ApprovalRoute::default(),
        None,
    );
    let sender = "a".repeat(64);

    drive_live_sop_actions(
        vec![Box::new(queued)],
        &mut vec![ChatMessage::system("parent system prompt")],
        &mut false,
        &CronAddProvider(AtomicUsize::new(0)),
        "mock",
        "mock-model",
        "mock-model",
        None,
        &tools,
        &crate::observability::NoopObserver,
        true,
        false,
        None,
        None,
        &zeroclaw_config::schema::MultimodalConfig::default(),
        None,
        5,
        None,
        &[],
        &[],
        None,
        None,
        &zeroclaw_config::schema::PacingConfig::default(),
        false,
        false,
        30_000,
        zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(100_000),
        None,
        &LoopKnobs::default(),
        "nostr",
        Some(&sender),
        &zeroclaw_api::ingress::Transport::Channel {
            kind: "nostr".to_string(),
            alias: "home".to_string(),
        },
        None,
        None,
        None,
        Some(approver.as_ref()),
        None,
        None,
        None,
        None,
        Some("outer"),
        None,
        Some(SopStepReassembly {
            config: &config,
            live_config: None,
            memory_owner: None,
            capabilities: None,
        }),
        None,
        &mut std::collections::HashMap::new(),
    )
    .await
    .expect("drive returns Ok");

    let recorded = recorded.lock().expect("args lock");
    assert_eq!(recorded.len(), 1, "the step must call cron_add once");
    assert_eq!(
        recorded[0]["delivery"],
        serde_json::json!({
            "mode": "announce",
            "channel": "nostr.home",
            "to": sender,
        })
    );
}

/// Same-agent control: a step naming the CURRENT agent keeps today's inline
/// behavior — shared parent history, parent identity, no re-assembly.
#[tokio::test]
async fn same_agent_step_keeps_shared_history_and_identity() {
    let (engine, run_id, action) = start_single_cross_agent_step("outer");
    let config = zeroclaw_config::schema::Config::default();
    let handle = SopStepReassembly {
        config: &config,
        live_config: None,
        memory_owner: None,
        capabilities: None,
    };

    let observer = IdentityCapture::default();
    let parent_provider = TextProvider;
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history = vec![ChatMessage::system("parent system prompt")];
    let mut exec_cache = std::collections::HashMap::new();

    drive_step(
        Arc::clone(&engine),
        action,
        &parent_provider,
        &parent_tools,
        &observer,
        &mut history,
        None,
        None,
        None,
        Some("outer"),
        Some(handle),
        None,
        &mut exec_cache,
    )
    .await;

    assert!(
        exec_cache.is_empty(),
        "a same-agent step must not re-assemble anything"
    );
    // Shared history: the step context and the loop's own messages land in
    // the parent transcript (inline behavior unchanged).
    assert!(
        history.iter().any(|m| m.content == "done"),
        "the same-agent nested loop appends to the shared history: {history:?}"
    );
    let pairs = observer.pairs.lock().expect("pairs lock");
    assert!(
        pairs
            .iter()
            .all(|(alias, parent)| alias.as_deref() == Some("outer") && parent.is_none()),
        "same-agent steps keep the outer identity with no parent correlation: {pairs:?}"
    );
    drop(pairs);
    assert_eq!(
        step1_result(&engine, &run_id).effective_agent.as_deref(),
        Some("outer")
    );
}

#[tokio::test]
async fn same_agent_step_excludes_existing_breadcrumb_from_trim_turn_count() {
    let (engine, _run_id, action) = start_single_cross_agent_step("outer");
    let config = zeroclaw_config::schema::Config::default();
    let handle = SopStepReassembly {
        config: &config,
        live_config: None,
        memory_owner: None,
        capabilities: None,
    };

    let parent_provider = TextProvider;
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history = vec![
        ChatMessage::system("parent system prompt"),
        crate::agent::history_trim::breadcrumb(),
        ChatMessage::user("old ".repeat(120_000)),
        ChatMessage::assistant("old reply"),
        ChatMessage::user("recent request"),
        ChatMessage::assistant("recent reply"),
    ];
    let mut history_has_trim_breadcrumb = true;
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);
    let mut exec_cache = std::collections::HashMap::new();

    drive_step(
        Arc::clone(&engine),
        action,
        &parent_provider,
        &parent_tools,
        &crate::observability::NoopObserver {},
        &mut history,
        Some(&mut history_has_trim_breadcrumb),
        Some(event_tx),
        None,
        Some("outer"),
        Some(handle),
        None,
        &mut exec_cache,
    )
    .await;

    let dropped_turns = std::iter::from_fn(|| event_rx.try_recv().ok())
        .find_map(|event| match event {
            TurnEvent::HistoryTrimmed { dropped_turns, .. } => Some(dropped_turns),
            _ => None,
        })
        .expect("the oversized old turn must emit a trim event");
    assert_eq!(
        dropped_turns, 1,
        "the synthetic breadcrumb must not be reported as a dropped user turn"
    );
    assert!(history_has_trim_breadcrumb);
    let breadcrumb = crate::agent::history_trim::breadcrumb();
    assert_eq!(
        history
            .iter()
            .filter(|message| {
                message.role == breadcrumb.role && message.content == breadcrumb.content
            })
            .count(),
        1,
        "repeated same-agent trimming must retain exactly one breadcrumb"
    );
}

#[tokio::test]
async fn same_agent_step_output_reaches_parent_capture_once() {
    let (engine, _run_id, action) = start_single_cross_agent_step("outer");
    let config = zeroclaw_config::schema::Config::default();
    let handle = SopStepReassembly {
        config: &config,
        live_config: None,
        memory_owner: None,
        capabilities: None,
    };

    let observer = IdentityCapture::default();
    let parent_provider = TextProvider;
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history = vec![ChatMessage::system("parent system prompt")];
    let mut capture: Vec<ChatMessage> = Vec::new();
    let mut exec_cache = std::collections::HashMap::new();

    drive_step(
        Arc::clone(&engine),
        action,
        &parent_provider,
        &parent_tools,
        &observer,
        &mut history,
        None,
        None,
        Some(&mut capture),
        Some("outer"),
        Some(handle),
        None,
        &mut exec_cache,
    )
    .await;

    // The capture must contain the step context (user message) and the
    // child loop's assistant output, each exactly once.
    assert!(
        !capture.is_empty(),
        "same-agent capture must not be empty: {capture:?}"
    );
    let user_count = capture.iter().filter(|m| m.role == "user").count();
    assert_eq!(
        user_count, 1,
        "exactly one user message in capture: {capture:?}"
    );
    let assistant_count = capture.iter().filter(|m| m.role == "assistant").count();
    assert_eq!(
        assistant_count, 1,
        "exactly one assistant message in capture: {capture:?}"
    );
}

// ── Fail-closed guards ───────────────────────────────────────────────────

/// A cross-agent step whose agent context cannot be assembled (unknown
/// agent in the handle's config) fails CLOSED at driver level: the step is
/// recorded Failed and the parent's tools never execute.
#[tokio::test]
async fn unassemblable_cross_agent_step_fails_closed() {
    let (engine, run_id, action) = start_single_cross_agent_step("stepper");
    // Bare config: no "stepper" agent exists, so assembly must fail.
    let config = zeroclaw_config::schema::Config::default();
    let handle = SopStepReassembly {
        config: &config,
        live_config: None,
        memory_owner: None,
        capabilities: None,
    };

    let shell_calls = Arc::new(AtomicUsize::new(0));
    let parent_tools =
        crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(ShellProbe {
            calls: Arc::clone(&shell_calls),
        })]);
    let provider = ShellCallingProvider;
    let mut history: Vec<ChatMessage> = Vec::new();
    let mut exec_cache = std::collections::HashMap::new();

    drive_step(
        Arc::clone(&engine),
        action,
        &provider,
        &parent_tools,
        &crate::observability::NoopObserver {},
        &mut history,
        None,
        None,
        None,
        Some("outer"),
        Some(handle),
        None,
        &mut exec_cache,
    )
    .await;

    assert_eq!(
        shell_calls.load(Ordering::SeqCst),
        0,
        "an unassemblable cross-agent step must not run with the parent's tools"
    );
    let result = step1_result(&engine, &run_id);
    assert_eq!(result.status, crate::sop::types::SopStepStatus::Failed);
    assert_eq!(
        result.effective_agent.as_deref(),
        Some("stepper"),
        "the record names the agent that SHOULD have run the failed step"
    );
}

/// A driver path with NO re-assembly handle must fail a cross-agent step
/// closed, never run it with the parent/delegate agent's tools.
#[tokio::test]
async fn no_handle_cross_agent_step_fails_closed_not_parent_scope() {
    let (engine, run_id, action) = start_single_cross_agent_step("other-agent");

    let shell_calls = Arc::new(AtomicUsize::new(0));
    // Parent/delegate scope: a sensitive tool the cross-agent step must never
    // reach.
    let parent_tools =
        crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(ShellProbe {
            calls: Arc::clone(&shell_calls),
        })]);
    let provider = ShellCallingProvider;
    let mut history: Vec<ChatMessage> = Vec::new();
    let mut exec_cache = std::collections::HashMap::new();

    drive_step(
        Arc::clone(&engine),
        action,
        &provider,
        &parent_tools,
        &crate::observability::NoopObserver {},
        &mut history,
        None,
        None,
        None,
        Some("outer"),
        None,
        None,
        &mut exec_cache,
    )
    .await;

    // Security property: the parent's sensitive tool never executed — the
    // cross-agent step did not run with the parent/delegate scope.
    assert_eq!(
        shell_calls.load(Ordering::SeqCst),
        0,
        "a no-handle cross-agent step must not run with the parent agent's tools"
    );

    // And the step is recorded FAILED (fail-closed), not Completed.
    assert_eq!(
        step1_result(&engine, &run_id).status,
        crate::sop::types::SopStepStatus::Failed,
        "the no-handle cross-agent step must fail closed"
    );
}

// ── Model-switch isolation ──────────────────────────────────────────────

/// The CHILD provider for the model-switch isolation regression: its
/// first (and only expected) call emits a tool call that queues a
/// pending model switch on whatever task-local switch state is ambient
/// when the tool runs — the CHILD's own if isolation holds, the
/// PARENT's if the leak regresses.
struct ChildSwitchProvider;

impl ::zeroclaw_api::attribution::Attributable for ChildSwitchProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "ChildSwitchProvider"
    }
}

#[async_trait::async_trait]
impl ModelProvider for ChildSwitchProvider {
    fn supports_native_tools(&self) -> bool {
        true
    }
    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<String> {
        Ok("ok".into())
    }
    async fn chat(
        &self,
        _request: zeroclaw_api::model_provider::ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<ChatResponse> {
        Ok(ChatResponse {
            text: Some(String::new()),
            tool_calls: vec![ToolCall {
                id: "00000000-0000-0000-0000-000000000099".into(),
                name: "child_model_switch".into(),
                arguments: "{}".into(),
                extra_content: None,
            }],
            usage: None,
            reasoning_content: None,
        })
    }
}

/// Test tool standing in for the real `model_switch` tool inside the
/// CHILD step: queues a pending switch to a provider/model DISTINCT from
/// both the parent's and the child's own current binding, via the
/// ambient task-local switch state (see `current_model_switch_state`).
struct ChildModelSwitchTool;

::zeroclaw_api::tool_attribution!(
    ChildModelSwitchTool,
    ::zeroclaw_api::attribution::ToolKind::Plugin
);

#[async_trait::async_trait]
impl crate::tools::Tool for ChildModelSwitchTool {
    fn name(&self) -> &str {
        "child_model_switch"
    }
    fn description(&self) -> &str {
        "test tool: queues a pending model switch from inside a cross-agent SOP step"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(&self, _args: serde_json::Value) -> Result<crate::tools::ToolResult> {
        let state = current_model_switch_state()?;
        *state.lock().expect("switch state lock") =
            Some(("child-provider".to_string(), "child-model".to_string()));
        Ok(crate::tools::ToolResult {
            success: true,
            output: "switch queued".to_string().into(),
            error: None,
        })
    }
}

/// Regression for the isolation gap: `drive_live_sop_actions` used to
/// clone the OUTER round's `model_switch_callback` straight into every
/// nested step `ToolLoop`, including cross-agent steps with their own
/// transcript/alias/turn id. A child's `model_switch` tool call then
/// mutated the SAME shared `Arc` the parent loop checks after every
/// iteration, so the CHILD's requested provider/model could silently
/// become the PARENT's. This passes a distinct `parent_switch_state`
/// `Arc` in — exactly what the real outer `run_tool_call_loop` threads
/// down as its own `model_switch_state` — and proves it is completely
/// untouched after a cross-agent child step's own `model_switch` fires.
#[tokio::test]
async fn cross_agent_step_model_switch_never_leaks_into_parent_loop() {
    let (engine, run_id, action) = start_single_cross_agent_step("stepper");
    let config = zeroclaw_config::schema::Config::default();
    let handle = SopStepReassembly {
        config: &config,
        live_config: None,
        memory_owner: None,
        capabilities: None,
    };

    let mut exec_cache = std::collections::HashMap::new();
    let mut stepper_agent = zeroclaw_config::schema::AliasedAgentConfig::default();
    stepper_agent.resolved.max_tool_iterations = 3;
    // Full autonomy so the test tool call executes directly — approval
    // gating for an unrecognized tool name is an orthogonal concern this
    // regression does not exercise.
    let stepper_risk_profile = zeroclaw_config::schema::RiskProfileConfig {
        level: zeroclaw_config::autonomy::AutonomyLevel::Full,
        ..zeroclaw_config::schema::RiskProfileConfig::default()
    };
    exec_cache.insert(
        "stepper".to_string(),
        OwnedAgentExecution {
            model_provider: Box::new(ChildSwitchProvider),
            provider_name: "child-original-provider".into(),
            model: "child-original-model".into(),
            temperature: None,
            tools_registry: crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![
                Box::new(ChildModelSwitchTool),
            ]),
            approval: crate::approval::ApprovalManager::for_non_interactive(&stepper_risk_profile),
            activated_tools: None,
            agent: stepper_agent,
            risk_profile: stepper_risk_profile,
            skills: Vec::new(),
            mcp_tool_names: std::collections::HashSet::new(),
            mcp_prompt_section: String::new(),
            shell_profile: None,
            execution_admission: None,
            // Test fixture: see the helper above.
            security: Arc::new(crate::security::SecurityPolicy::default()),
        },
    );

    // The PARENT's own switch state — exactly the `Arc` the real outer
    // `run_tool_call_loop` creates for its round and hands down to
    // `drive_live_sop_actions`.
    let parent_switch_state: ModelSwitchCallback = Arc::new(std::sync::Mutex::new(None));

    let parent_provider = TextProvider;
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history: Vec<ChatMessage> = Vec::new();

    drive_step(
        Arc::clone(&engine),
        action,
        &parent_provider,
        &parent_tools,
        &crate::observability::NoopObserver {},
        &mut history,
        None,
        None,
        None,
        Some("outer"),
        Some(handle),
        Some(Arc::clone(&parent_switch_state)),
        &mut exec_cache,
    )
    .await;

    // The parent's own switch state must be untouched: the child's
    // `model_switch` tool call must never mutate the SAME `Arc` the
    // enclosing round would check on its own next iteration. Under the
    // bug (`drive_live_sop_actions` forwarding its switch-state
    // parameter straight into the child `ToolLoop`), this would observe
    // `Some(("child-provider", "child-model"))` instead.
    assert_eq!(
        *parent_switch_state
            .lock()
            .expect("parent switch state lock"),
        None,
        "a cross-agent child step's model_switch must never mutate the parent's own switch state"
    );

    // The child's own request was still observed — not silently dropped
    // by the isolation fix: the step is recorded Failed, naming exactly
    // the child's requested provider/model.
    let step = step1_result(&engine, &run_id);
    assert_eq!(
        step.status,
        crate::sop::types::SopStepStatus::Failed,
        "the child's own model_switch must still surface as this step's outcome"
    );
    assert!(
        step.output.contains("child-provider") && step.output.contains("child-model"),
        "the step failure must name the CHILD's own requested switch: {}",
        step.output
    );
}

/// Regression for the unbounded live-turn deterministic drive: both
/// headless drivers cap at `MAX_HEADLESS_DRIVE_STEPS` because
/// `StepFailure::Goto`/`routing.next` take arbitrary step numbers and
/// nothing validates that routes are acyclic. `drive_live_sop_actions`
/// advanced `DeterministicStep` in place and continued its enclosing
/// `loop` with no iteration bound, so a cyclic route reached through an
/// agent turn spun forever, taking and releasing the engine mutex on
/// every iteration. The live path must agree with the other two drivers:
/// terminalize the run as `Failed` and release its admission claim.
#[tokio::test]
async fn cyclic_deterministic_route_exhausts_the_live_turn_step_budget() {
    use crate::sop::types::{
        Sop, SopEvent, SopExecutionMode, SopPriority, SopRunStatus, SopStep, SopStepKind,
        SopTrigger, SopTriggerSource,
    };
    use zeroclaw_config::schema::SopConfig;

    // 1 -> 2 -> 1 -> ... : a two-node cycle of always-succeeding
    // capabilities, so nothing but the budget can end the run.
    let cap_step = |number: u32, next: u32| {
        let mut step = SopStep {
            number,
            title: format!("Capability {number}"),
            kind: SopStepKind::Capability,
            capability: Some("noop".into()),
            ..SopStep::default()
        };
        step.routing.next = Some(next);
        step
    };
    let sop = Sop {
        name: "cyclic".to_string(),
        description: "cyclic deterministic route".to_string(),
        version: "1.0.0".to_string(),
        priority: SopPriority::Normal,
        execution_mode: SopExecutionMode::Deterministic,
        triggers: vec![SopTrigger::Manual],
        steps: vec![cap_step(1, 2), cap_step(2, 1)],
        cooldown_secs: 0,
        max_concurrent: 1,
        location: None,
        deterministic: true,
        admission_policy: Default::default(),
        max_pending_approvals: 0,
        agent: None,
        decision: None,
    };
    // A step is revisited every other iteration, so the per-step visit
    // bound must stay well above the drive budget for this test to prove
    // the BUDGET is what stops the loop.
    crate::install_default_ports();
    let mut engine = crate::sop::SopEngine::new(SopConfig {
        max_step_visits: u32::MAX,
        ..SopConfig::default()
    });
    engine.set_sops_for_test(vec![sop]);
    let action = engine
        .start_run(
            "cyclic",
            SopEvent {
                source: SopTriggerSource::Manual,
                topic: None,
                payload: None,
                timestamp: "2026-08-22T00:00:00Z".to_string(),
            },
        )
        .expect("run starts");
    let run_id = match &action {
        crate::sop::types::SopRunAction::DeterministicStep { run_id, .. } => run_id.clone(),
        other => panic!("expected a DeterministicStep, got {other:?}"),
    };
    let engine = Arc::new(std::sync::Mutex::new(engine));

    let parent_provider = TextProvider;
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history: Vec<ChatMessage> = Vec::new();
    let mut exec_cache = std::collections::HashMap::new();

    // Without the bound this call never returns.
    drive_step(
        Arc::clone(&engine),
        action,
        &parent_provider,
        &parent_tools,
        &crate::observability::NoopObserver {},
        &mut history,
        None,
        None,
        None,
        None,
        None,
        None,
        &mut exec_cache,
    )
    .await;

    let guard = engine.lock().expect("engine lock");
    let run = guard.get_run(&run_id).expect("run retained after budget");
    assert_eq!(
        run.status,
        SopRunStatus::Failed,
        "an exhausted live-turn budget must terminalize the run"
    );
    assert!(
        !guard.active_runs().contains_key(&run_id),
        "the failed run must leave the active set so its admission claim is released"
    );
    assert_eq!(
        run.step_results.len(),
        crate::sop::executor::MAX_HEADLESS_DRIVE_STEPS,
        "the live driver must execute exactly MAX_HEADLESS_DRIVE_STEPS capabilities, \
         the same bound both headless drivers use"
    );
}

#[tokio::test]
async fn cross_agent_sop_step_uses_target_native_level_and_preserves_parent_budget() {
    use zeroclaw_api::model_provider::{NativeThinkingParams, ThinkingLevel};

    let budget = NativeThinkingParams {
        budget_tokens: 4096,
        display: None,
    };
    for (parent_level, parent_budget, child_native, child_level, expected) in [
        (
            Some(ThinkingLevel::High),
            Some(budget),
            false,
            ThinkingLevel::Low,
            None,
        ),
        (
            None,
            None,
            true,
            ThinkingLevel::Low,
            Some(ThinkingLevel::Low),
        ),
        (
            Some(ThinkingLevel::Low),
            Some(budget),
            true,
            ThinkingLevel::Max,
            Some(ThinkingLevel::Max),
        ),
    ] {
        let (engine, run_id, action) = start_single_cross_agent_step("stepper");
        let temp = tempfile::TempDir::new().expect("tempdir");
        let config = zeroclaw_config::schema::Config {
            data_dir: temp.path().join("data"),
            config_path: temp.path().join("config.toml"),
            ..Default::default()
        };
        let handle = SopStepReassembly {
            config: &config,
            live_config: None,
            memory_owner: None,
            capabilities: None,
        };
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut child = seeded_owned(
            Arc::clone(&requests),
            Vec::new(),
            std::collections::HashSet::new(),
            Vec::new(),
            None,
        );
        child.agent.resolved.thinking.native_thinking = child_native;
        child.agent.resolved.thinking.default_level = child_level;
        let mut exec_cache = std::collections::HashMap::from([("stepper".to_string(), child)]);
        let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![ChatMessage::system("parent")];
        zeroclaw_api::NATIVE_THINKING_OVERRIDE
            .scope(parent_budget, async {
                zeroclaw_api::NATIVE_THINKING_LEVEL
                    .scope(parent_level, async {
                        drive_step(
                            Arc::clone(&engine),
                            action,
                            &TextProvider,
                            &parent_tools,
                            &crate::observability::NoopObserver {},
                            &mut history,
                            None,
                            None,
                            None,
                            Some("outer"),
                            Some(handle),
                            None,
                            &mut exec_cache,
                        )
                        .await;
                        assert_eq!(zeroclaw_api::current_native_thinking_level(), parent_level);
                        assert_eq!(
                            zeroclaw_api::NATIVE_THINKING_OVERRIDE.with(|value| *value),
                            parent_budget
                        );
                    })
                    .await;
            })
            .await;
        let captured = requests.lock().expect("capture lock");
        assert!(
            !captured.is_empty(),
            "the step agent must receive a request"
        );
        for request in captured.iter() {
            assert_eq!(request.3, expected);
            assert_eq!(request.4, parent_budget);
        }
        assert_eq!(
            step1_result(&engine, &run_id).status,
            crate::sop::types::SopStepStatus::Completed
        );
    }
}

#[tokio::test]
async fn same_agent_sop_step_keeps_parent_level_when_owner_requires_reassembly() {
    use zeroclaw_api::memory_traits::PrincipalScope;
    use zeroclaw_api::model_provider::ThinkingLevel;

    let owner = PrincipalScope::new("fixture-owner").with_agent(Some("outer".to_string()));
    let (engine, run_id, action) = start_single_cross_agent_step_for("outer", Some(owner.clone()));
    let temp = tempfile::TempDir::new().expect("tempdir");
    let config = zeroclaw_config::schema::Config {
        data_dir: temp.path().join("data"),
        config_path: temp.path().join("config.toml"),
        ..Default::default()
    };
    let handle = SopStepReassembly {
        config: &config,
        live_config: None,
        memory_owner: None,
        capabilities: None,
    };
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut child = seeded_owned(
        Arc::clone(&requests),
        Vec::new(),
        std::collections::HashSet::new(),
        Vec::new(),
        None,
    );
    child.agent.resolved.thinking.native_thinking = true;
    child.agent.resolved.thinking.default_level = ThinkingLevel::High;
    let key = format!(
        "outer\u{0}{}\u{0}{:?}\u{0}{:?}\u{0}{:?}",
        owner.principal_id, owner.agent_alias, owner.namespace, owner.tenant_id
    );
    let mut exec_cache = std::collections::HashMap::from([(key, child)]);
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history = vec![ChatMessage::system("parent")];
    zeroclaw_api::NATIVE_THINKING_LEVEL
        .scope(Some(ThinkingLevel::Low), async {
            drive_step(
                Arc::clone(&engine),
                action,
                &TextProvider,
                &parent_tools,
                &crate::observability::NoopObserver {},
                &mut history,
                None,
                None,
                None,
                Some("outer"),
                Some(handle),
                None,
                &mut exec_cache,
            )
            .await;
            assert_eq!(
                zeroclaw_api::current_native_thinking_level(),
                Some(ThinkingLevel::Low)
            );
        })
        .await;
    let captured = requests.lock().expect("capture lock");
    assert!(
        !captured.is_empty(),
        "the reassembled agent must receive a request"
    );
    assert!(
        captured
            .iter()
            .all(|request| request.3 == Some(ThinkingLevel::Low))
    );
    assert_eq!(
        step1_result(&engine, &run_id).status,
        crate::sop::types::SopStepStatus::Completed
    );
}

#[tokio::test]
async fn same_agent_sop_step_keeps_parent_level_without_reassembly() {
    use zeroclaw_api::model_provider::ThinkingLevel;

    let (engine, run_id, action) = start_single_cross_agent_step("outer");
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let parent_provider = CaptureProvider {
        requests: Arc::clone(&requests),
        metered_text: false,
    };
    let parent_tools = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
    let mut history = vec![ChatMessage::system("parent")];
    let mut exec_cache = std::collections::HashMap::new();
    zeroclaw_api::NATIVE_THINKING_LEVEL
        .scope(Some(ThinkingLevel::Minimal), async {
            drive_step(
                Arc::clone(&engine),
                action,
                &parent_provider,
                &parent_tools,
                &crate::observability::NoopObserver {},
                &mut history,
                None,
                None,
                None,
                Some("outer"),
                None,
                None,
                &mut exec_cache,
            )
            .await;
            assert_eq!(
                zeroclaw_api::current_native_thinking_level(),
                Some(ThinkingLevel::Minimal)
            );
        })
        .await;
    let captured = requests.lock().expect("capture lock");
    assert!(
        !captured.is_empty(),
        "the parent provider must receive a request"
    );
    assert!(
        captured
            .iter()
            .all(|request| request.3 == Some(ThinkingLevel::Minimal))
    );
    assert_eq!(
        step1_result(&engine, &run_id).status,
        crate::sop::types::SopStepStatus::Completed
    );
}

/// Drives a step loop into a trim: the first reply is a malformed tool
/// call, whose feedback row opens a second turn, and the second request
/// overflows, so recovery drops the turn before it and retries.
struct TrimmingProvider {
    requests: Arc<std::sync::Mutex<Vec<Vec<ChatMessage>>>>,
}

impl ::zeroclaw_api::attribution::Attributable for TrimmingProvider {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Provider(
            ::zeroclaw_api::attribution::ProviderKind::Model(
                ::zeroclaw_api::attribution::ModelProviderKind::Custom,
            ),
        )
    }
    fn alias(&self) -> &str {
        "TrimmingProvider"
    }
}

#[async_trait::async_trait]
impl ModelProvider for TrimmingProvider {
    async fn chat_with_system(
        &self,
        _system_prompt: Option<&str>,
        _message: &str,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<String> {
        Ok("step-done".into())
    }

    async fn chat(
        &self,
        request: zeroclaw_api::model_provider::ChatRequest<'_>,
        _model: &str,
        _temperature: Option<f64>,
    ) -> Result<ChatResponse> {
        let sent = {
            let mut requests = self.requests.lock().expect("capture lock");
            requests.push(request.messages.to_vec());
            requests.len()
        };
        let text = match sent {
            1 => "<tool_call>{\"name\":\"echo\",\"arguments\":{\"text\":\"hi\"}</tool_call>",
            2 => return Err(anyhow::Error::msg("maximum context length exceeded")),
            _ => "step-done",
        };
        Ok(ChatResponse {
            text: Some(text.to_string()),
            tool_calls: Vec::new(),
            usage: None,
            reasoning_content: None,
        })
    }
}

/// The client's breadcrumb context describes the parent transcript. A step
/// run by another agent trims a transcript of its own, for its own
/// provider, so its breadcrumb must not carry it; a step on the parent
/// transcript must.
#[tokio::test]
async fn only_a_step_on_the_parent_transcript_carries_the_breadcrumb_context() {
    for step_agent in [Some("stepper"), None] {
        let (engine, run_id, action) = start_single_step_for(step_agent, None, None);
        let config = zeroclaw_config::schema::Config::default();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let trimming = || TrimmingProvider {
            requests: Arc::clone(&requests),
        };
        let mut exec_cache = std::collections::HashMap::new();
        let mut stepper = seeded_owned(
            Arc::new(std::sync::Mutex::new(Vec::new())),
            vec![Box::new(NamedTool("echo"))],
            std::collections::HashSet::new(),
            Vec::new(),
            None,
        );
        stepper.model_provider = Box::new(trimming());
        exec_cache.insert("stepper".to_string(), stepper);

        let parent_provider = trimming();
        let parent_tools =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(NamedTool(
                "echo",
            ))]);
        let mut history = vec![
            ChatMessage::system("parent system prompt"),
            ChatMessage::user("parent request"),
        ];
        crate::agent::history_trim::scope_breadcrumb_context(
            Some(Arc::from(PARENT_MARKER)),
            drive_step(
                Arc::clone(&engine),
                action,
                &parent_provider,
                &parent_tools,
                &crate::observability::NoopObserver {},
                &mut history,
                None,
                None,
                None,
                Some("outer"),
                Some(SopStepReassembly {
                    config: &config,
                    live_config: None,
                    memory_owner: None,
                    capabilities: None,
                }),
                None,
                &mut exec_cache,
            ),
        )
        .await;

        assert_eq!(
            step1_result(&engine, &run_id).status,
            crate::sop::types::SopStepStatus::Completed
        );
        let notice = crate::i18n::get_required_cli_string("history-trim-breadcrumb");
        let captured = requests.lock().expect("capture lock");
        assert_eq!(captured.len(), 3, "malformed, overflow, retry");
        let breadcrumb = captured[2]
            .iter()
            .find(|message| message.content.starts_with(notice.as_str()))
            .expect("the retried request carries the trim breadcrumb");
        assert_eq!(
            breadcrumb.content.contains(PARENT_MARKER),
            step_agent.is_none(),
            "step agent {step_agent:?}: {breadcrumb:?}"
        );
    }
}
