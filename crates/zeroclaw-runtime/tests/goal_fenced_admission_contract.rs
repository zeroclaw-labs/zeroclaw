use std::sync::{
    Arc, Mutex, Once,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use tokio::{
    sync::Notify,
    time::{Duration, timeout},
};
use zeroclaw_api::{
    model_provider::{ChatMessage, TokenUsage},
    task::TaskStatus,
};
use zeroclaw_commands::goal::{GoalBudgetSelection, GoalCommand};
use zeroclaw_config::{
    cost::CostTracker,
    goal::{GoalConfig, GoalVerifierConfig},
    live::LiveConfig,
    providers::ModelProviderRef,
    schema::{
        AliasedAgentConfig, Config, CostConfig, MatrixConfig, ModelProviderConfig,
        OpenAIModelProviderConfig,
    },
};
use zeroclaw_goal::{
    GoalAccountingState, GoalExecutionNotice, GoalExecutionScope, GoalExecutionSupervisor,
    GoalHostSettingsSource, GoalIngressContext, GoalIngressPrincipal, GoalOperationScope,
    GoalParentTurn, GoalParentTurnCheckpoint, GoalParentTurnKind, GoalParentTurnResult,
    GoalPauseReason, GoalResponse, GoalRuntime, GoalSessionBinding, GoalSessionDriver,
    GoalSessionExecutionLease, GoalSessionKey, GoalSessionLease, GoalTaskRegistry,
    GoalTransitionResult, GoalVerifierResult, GoalVerifierTurn,
    accounting::{
        GOAL_OPERATION_ACCOUNTING, GoalOperationFenced, GoalOperationRequest,
        GoalOperationSettlement, GoalUsageEvent,
    },
    control::GoalParentTurnInput,
};
use zeroclaw_runtime::{
    control_plane::SqliteTaskStore,
    goal_accounting::{ModelProviderGoalUsagePricer, RuntimeGoalOperationAccountingFactory},
};

#[path = "support/goal_transition_fault.rs"]
#[allow(
    dead_code,
    reason = "shared fault fixture serves several integration targets"
)]
mod goal_transition_fault;
use goal_transition_fault::{FenceAdmissionObservation, FinishFaultRegistry};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Window {
    Parent,
    ForegroundChild,
    Verifier,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Control {
    Pause,
    PauseAndResume,
    Restart,
    ExternalCancellation,
    Cancel,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Uncertainty {
    None,
    Pending,
    Missing,
}

struct FenceGate {
    ready: Notify,
    released: Notify,
    reached: AtomicUsize,
}

struct FenceDriver {
    key: GoalSessionKey,
    gate: Arc<FenceGate>,
    window: Window,
    fence_at_dispatch: bool,
    plain_error: bool,
    uncertainty: Uncertainty,
    store: Arc<SqliteTaskStore>,
    events: Arc<Mutex<Vec<String>>>,
}

struct FenceLease {
    key: GoalSessionKey,
    gate: Arc<FenceGate>,
    window: Window,
    fence_at_dispatch: bool,
    plain_error: bool,
    uncertainty: Uncertainty,
    store: Arc<SqliteTaskStore>,
    events: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl GoalSessionDriver for FenceDriver {
    fn session_key(&self) -> &GoalSessionKey {
        &self.key
    }

    async fn bind(&self, _: &GoalIngressContext) -> anyhow::Result<GoalSessionLease> {
        Ok(GoalSessionLease::new(
            GoalSessionBinding::new(self.key.clone()),
            (),
        ))
    }

    async fn acquire_execution(
        &self,
        _: &GoalIngressContext,
        _: &GoalExecutionScope,
        _: &GoalParentTurnCheckpoint,
    ) -> anyhow::Result<Box<dyn GoalSessionExecutionLease>> {
        Ok(Box::new(FenceLease {
            key: self.key.clone(),
            gate: self.gate.clone(),
            window: self.window,
            fence_at_dispatch: self.fence_at_dispatch,
            plain_error: self.plain_error,
            uncertainty: self.uncertainty,
            store: self.store.clone(),
            events: self.events.clone(),
        }))
    }
}

impl FenceLease {
    async fn settled_operation(&self) -> anyhow::Result<()> {
        let accountant = GOAL_OPERATION_ACCOUNTING.with(Clone::clone).unwrap();
        accountant
            .admit(GoalOperationRequest::new("fixture.route", "fixture-model"))
            .await?;
        accountant
            .settle(GoalOperationSettlement {
                accounting_state: GoalAccountingState::Complete,
                issues: Vec::new(),
                events: vec![GoalUsageEvent {
                    provider_ref: "fixture.route".into(),
                    model: "fixture-model".into(),
                    usage: TokenUsage {
                        input_tokens: Some(10),
                        output_tokens: Some(2),
                        cached_input_tokens: Some(0),
                        cache_creation_input_tokens: Some(0),
                        ..Default::default()
                    },
                    pricing: zeroclaw_goal::accounting::GoalUsagePricing::RateSheet,
                }],
            })
            .await
    }

    async fn fenced_admission(&self, scope: &GoalOperationScope) -> anyhow::Result<()> {
        let accountant = GOAL_OPERATION_ACCOUNTING.with(Clone::clone).unwrap();
        let request = GoalOperationRequest::new("fixture.route", "fixture-model");
        if self.fence_at_dispatch {
            accountant.admit(request.clone()).await?;
        }
        // Inject uncertainty only in the named negative controls. Already-known
        // usage and real tool pairing remain unchanged in every scenario.
        if self.uncertainty != Uncertainty::None {
            let execution = scope.execution();
            assert_eq!(
                self.store
                    .admit_pending_operation(
                        execution.task_id(),
                        execution.session_id(),
                        execution.execution_epoch(),
                        "fixture-unsettled-operation",
                    )
                    .await?,
                GoalTransitionResult::Applied
            );
            if self.uncertainty == Uncertainty::Missing {
                assert_eq!(
                    self.store
                        .settle_pending_operation(
                            execution.task_id(),
                            execution.session_id(),
                            execution.execution_epoch(),
                            "fixture-unsettled-operation",
                            GoalAccountingState::Missing,
                        )
                        .await?,
                    GoalTransitionResult::Applied
                );
            }
        }
        self.gate.reached.fetch_add(1, Ordering::SeqCst);
        self.gate.ready.notify_one();
        self.gate.released.notified().await;
        let error = if self.plain_error {
            anyhow::Error::msg("fixture plain parent failure after pause")
        } else if self.fence_at_dispatch {
            // This is the refused pre-send dispatch found with a real reload.
            // Admission made a durable slot, but no provider request ran.
            let Err(error) = accountant.begin_dispatch().await else {
                panic!("reload must win before the provider dispatch");
            };
            assert_eq!(
                error.downcast_ref::<GoalOperationFenced>(),
                Some(&GoalOperationFenced::ADMISSION_FENCE_LOST)
            );
            accountant.release_unstarted().await?;
            error
        } else {
            accountant
                .admit(request)
                .await
                .expect_err("the exact epoch was fenced before admission")
        };
        let error = if self.window == Window::ForegroundChild {
            error.context(zeroclaw_api::tool::GoalChildOperationError)
        } else {
            error
        };
        if !GoalOperationFenced::defer_model_admission_error(&error) {
            self.events
                .lock()
                .unwrap()
                .push(format!("host_error:{error}"));
        }
        Err(error)
    }
}

#[async_trait]
impl GoalSessionExecutionLease for FenceLease {
    async fn checkpoint_refused_parent_turn(
        &mut self,
        _scope: &zeroclaw_goal::GoalExecutionScope,
    ) -> anyhow::Result<()> {
        anyhow::bail!("fixture does not own a refused parent checkpoint")
    }

    fn session_key(&self) -> &GoalSessionKey {
        &self.key
    }
    async fn canonical_history(
        &mut self,
        _: &GoalParentTurnInput,
    ) -> anyhow::Result<Vec<ChatMessage>> {
        Ok(vec![])
    }

    async fn run_parent_turn(
        &mut self,
        scope: &GoalOperationScope,
        turn: GoalParentTurn,
    ) -> anyhow::Result<GoalParentTurnResult> {
        self.settled_operation().await?;
        let batch = zeroclaw_goal::tool_pairing::admit_goal_tool_batch(1)
            .await?
            .unwrap();
        if self.window == Window::ForegroundChild {
            let _permit = zeroclaw_goal::child_fence::admit_goal_child()
                .await?
                .expect("foreground child participates in the Goal fence");
            let result = zeroclaw_goal::child_fence::scope_goal_child(Box::pin(
                self.fenced_admission(scope),
            ))
            .await;
            batch.settle()?;
            result?;
        } else {
            batch.settle()?;
            if self.window == Window::Parent && turn.kind != GoalParentTurnKind::Resume {
                self.fenced_admission(scope).await?;
            }
        }
        GoalParentTurnResult::from_completed_agent_turn(
            "bounded candidate".into(),
            vec![ChatMessage::assistant("bounded candidate")],
        )
    }

    async fn run_verifier(
        &mut self,
        scope: &GoalOperationScope,
        _: GoalVerifierTurn,
    ) -> anyhow::Result<GoalVerifierResult> {
        self.settled_operation().await?;
        if self.window != Window::Verifier {
            assert_eq!(self.gate.reached.load(Ordering::SeqCst), 1);
            return Ok(GoalVerifierResult {
                response: r#"{"decision":"complete","reason":"done","blockers":[]}"#.into(),
                attribution: None,
            });
        }
        self.fenced_admission(scope).await?;
        unreachable!("the fenced verifier cannot produce a decision")
    }

    async fn append_parent_candidate(&mut self, _: String) -> anyhow::Result<()> {
        Ok(())
    }

    async fn publish_goal_core_error(&mut self, error: &anyhow::Error) -> anyhow::Result<()> {
        self.events
            .lock()
            .unwrap()
            .push(format!("core_error:{error:#}"));
        Ok(())
    }

    async fn publish_model_admission_interrupted(&mut self) -> anyhow::Result<()> {
        self.events
            .lock()
            .unwrap()
            .push("model_admission_interrupted".into());
        Ok(())
    }

    async fn publish_goal_notice(&mut self, notice: GoalExecutionNotice) -> anyhow::Result<()> {
        self.events
            .lock()
            .unwrap()
            .push(format!("notice:{notice:?}"));
        Ok(())
    }
}

fn fixture_settings_source() -> GoalHostSettingsSource {
    let mut config = Config {
        goal: GoalConfig {
            enabled: true,
            default_token_limit: Some(100),
            verifier: GoalVerifierConfig {
                model_provider: ModelProviderRef::new("openai.default"),
                model: None,
            },
            ..Default::default()
        },
        ..Default::default()
    };
    config.agents.insert(
        "fixture-agent".into(),
        AliasedAgentConfig {
            channels: vec!["matrix.fixture".into()],
            ..Default::default()
        },
    );
    config.channels.matrix.insert(
        "fixture".into(),
        MatrixConfig {
            enabled: true,
            homeserver: "https://matrix.example.invalid".into(),
            ..Default::default()
        },
    );
    config.providers.models.openai.insert(
        "default".into(),
        OpenAIModelProviderConfig {
            base: ModelProviderConfig {
                model: Some("fixture-model".into()),
                ..Default::default()
            },
        },
    );
    let live = LiveConfig::new(config);
    GoalHostSettingsSource::new(live.handle(), 42, "fixture-boot").unwrap()
}

async fn run_case(
    key: GoalSessionKey,
    window: Window,
    control: Control,
    plain_error: bool,
    uncertainty: Uncertainty,
) {
    static LOG_INIT: Once = Once::new();
    LOG_INIT.call_once(|| {
        zeroclaw_log::try_install_capture_subscriber();
        drop(zeroclaw_log::subscribe_or_install());
    });
    let mut log_events = zeroclaw_log::subscribe().unwrap();
    let ingress = GoalIngressContext::trusted(
        key.clone(),
        "fixture-agent",
        match &key {
            GoalSessionKey::Matrix { .. } => "matrix:fixture:!room:example.invalid".to_owned(),
            GoalSessionKey::ZeroCode { raw_session_id } => format!("zerocode:{raw_session_id}"),
        },
        match &key {
            GoalSessionKey::Matrix { .. } => GoalIngressPrincipal::Matrix {
                raw_mxid: "@fixture:example.invalid".into(),
            },
            GoalSessionKey::ZeroCode { .. } => GoalIngressPrincipal::ZeroCode {
                tui_id: "fixture-owner".into(),
            },
        },
    )
    .unwrap();
    let store = Arc::new(SqliteTaskStore::new_in_memory().unwrap());
    let observation = Arc::new(FenceAdmissionObservation::default());
    let registry = Arc::new(FinishFaultRegistry::observing_fence(
        store.clone(),
        observation.clone(),
    ));
    let runtime = GoalRuntime::new(registry.clone());
    let directory = tempfile::tempdir().unwrap();
    let tracker = Arc::new(CostTracker::new(CostConfig::default(), directory.path()).unwrap());
    let accounting = Arc::new(
        RuntimeGoalOperationAccountingFactory::new(
            registry.clone(),
            tracker.clone(),
            "fixture-agent",
            Arc::new(ModelProviderGoalUsagePricer::new(Arc::default())),
        )
        .unwrap(),
    );
    let supervisor = Arc::new(GoalExecutionSupervisor::new(Arc::new(
        runtime.execution_engine(accounting),
    )));
    let gate = Arc::new(FenceGate {
        ready: Notify::new(),
        released: Notify::new(),
        reached: AtomicUsize::new(0),
    });
    let events = Arc::new(Mutex::new(vec![]));
    let fence_at_dispatch =
        control == Control::Restart && uncertainty == Uncertainty::None && !plain_error;
    let driver = Arc::new(FenceDriver {
        key: key.clone(),
        gate: gate.clone(),
        window,
        fence_at_dispatch,
        plain_error,
        uncertainty,
        store: store.clone(),
        events: events.clone(),
    });
    let source = fixture_settings_source();
    let mut started = supervisor
        .submit(
            &source.snapshot().settings(),
            ingress.clone(),
            driver.clone(),
            GoalCommand::Start {
                paused: false,
                budget: GoalBudgetSelection::Defaults,
                objective: "finish bounded work".into(),
            },
        )
        .await
        .unwrap();
    let original = store
        .current_goal_for_session(&key.durable_id())
        .await
        .unwrap()
        .unwrap();
    zeroclaw_log::record!(
        INFO,
        zeroclaw_log::Event::new(module_path!(), zeroclaw_log::Action::Note)
            .with_attrs(serde_json::json!({"task_id":original.id,"fixture_diagnostic_probe":true})),
        "Fence contract diagnostic capture probe"
    );
    supervisor
        .launch_after_response(&source, &mut started)
        .await
        .unwrap();
    timeout(Duration::from_secs(5), gate.ready.notified())
        .await
        .unwrap();
    let control_result = match control {
        Control::Pause | Control::PauseAndResume | Control::Cancel => {
            let mut submission = supervisor
                .submit(
                    &source.snapshot().settings(),
                    ingress.clone(),
                    driver.clone(),
                    if control == Control::Cancel {
                        GoalCommand::Cancel
                    } else {
                        GoalCommand::Pause { immediate: true }
                    },
                )
                .await
                .unwrap();
            let fenced = store
                .current_goal_for_session(&key.durable_id())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(fenced.execution_epoch, original.execution_epoch + 1);
            gate.released.notify_one();
            timeout(
                Duration::from_secs(5),
                supervisor.launch_after_response(&source, &mut submission),
            )
            .await
            .unwrap()
            .unwrap()
        }
        Control::Restart | Control::ExternalCancellation => {
            let controller = supervisor.clone();
            let session = key.durable_id();
            let task = zeroclaw_spawn::spawn!(async move {
                if control == Control::Restart {
                    controller.pause_for_restart().await
                } else {
                    let cancellation = controller
                        .capture_external_cancellation(&session)
                        .await?
                        .expect("the admitted Goal owns an external-stop scope")
                        .fence()
                        .await
                        .drain()
                        .await;
                    assert!(cancellation.operation_drained);
                    if let Some(delivery) = cancellation.failure_notice {
                        delivery.withdraw().await;
                    }
                    cancellation.error.map_or(Ok(()), Err)
                }
            });
            timeout(
                Duration::from_secs(5),
                observation.control_committed.notified(),
            )
            .await
            .unwrap();
            assert!(
                events.lock().unwrap().is_empty(),
                "a committed reload fence is not yet a settled pause"
            );
            gate.released.notify_one();
            timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            None
        }
    };
    let task = store
        .current_goal_for_session(&key.durable_id())
        .await
        .unwrap()
        .unwrap();
    let goal = store.get_goal_task(&task.id).await.unwrap().unwrap();
    assert_eq!(gate.reached.load(Ordering::SeqCst), 1);
    assert_eq!(registry.fault_counts(), (0, 0, 0));
    assert_eq!(
        observation.operation_admissions.load(Ordering::SeqCst),
        1 + usize::from(window == Window::Verifier) + usize::from(fence_at_dispatch)
    );
    assert_eq!(observation.tool_admissions.load(Ordering::SeqCst), 1);
    assert_eq!(observation.tool_settlements.load(Ordering::SeqCst), 1);
    assert!(goal.pending_tool_batch_id.is_none() && goal.pending_tool_epoch.is_none());
    assert!(goal.pending_call_id.is_none() && goal.pending_call_epoch.is_none());
    assert_eq!(
        tracker.get_usage_totals_for_task(&task.id).unwrap().0,
        if window == Window::Verifier { 24 } else { 12 }
    );
    let expected_status = if control == Control::Cancel {
        TaskStatus::Cancelled
    } else if uncertainty != Uncertainty::None {
        TaskStatus::Failed
    } else {
        TaskStatus::Paused
    };
    let events = events.lock().unwrap().clone();
    let mut terminal_verifier_diagnostics = 0;
    let mut diagnostic_probes = 0;
    let mut verifier_operation_diagnostics = 0;
    loop {
        match log_events.try_recv() {
            Ok(event) => {
                if event["attributes"]["task_id"] == task.id {
                    if event["attributes"]["fixture_diagnostic_probe"] == true {
                        diagnostic_probes += 1;
                    }
                    if event["attributes"]["validation_outcome"] == "operation_failed" {
                        verifier_operation_diagnostics += 1;
                    }
                }
                if event["attributes"]["task_id"] == task.id
                    && event["attributes"]["controller_action"] == "terminal_failure"
                {
                    terminal_verifier_diagnostics += 1;
                }
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
            Err(error) => panic!("canonical diagnostic capture lost evidence: {error}"),
        }
    }
    assert_eq!(
        diagnostic_probes, 1,
        "the canonical diagnostic observer must be live"
    );
    if window == Window::Verifier {
        eprintln!(
            "verifier operation diagnostics: {verifier_operation_diagnostics}; terminal: {terminal_verifier_diagnostics}"
        );
    }
    assert_eq!(
        task.status, expected_status,
        "events={events:?}; late={control_result:?}"
    );
    assert_eq!(
        goal.accounting_state,
        match uncertainty {
            Uncertainty::None => GoalAccountingState::Complete,
            Uncertainty::Pending => GoalAccountingState::OutcomeUnknown,
            Uncertainty::Missing => GoalAccountingState::Missing,
        }
    );
    if expected_status != TaskStatus::Failed {
        if plain_error {
            assert_eq!(
                events,
                ["host_error:fixture plain parent failure after pause"]
            );
        } else if control == Control::Restart {
            assert_eq!(
                events,
                ["model_admission_interrupted", "notice:PausedForReload"]
            );
            let status = supervisor
                .submit(
                    &source.snapshot().settings(),
                    ingress.clone(),
                    driver.clone(),
                    GoalCommand::Status,
                )
                .await
                .unwrap();
            let GoalResponse::Status(status) = status.response() else {
                panic!("a clean reload must leave an inspectable Goal");
            };
            assert_eq!(status.task_id, original.id);
            assert!(status.resumable);
        } else {
            assert_eq!(events, ["model_admission_interrupted"]);
        }
        assert_eq!(terminal_verifier_diagnostics, 0);
        assert_eq!(verifier_operation_diagnostics, 0);
        assert_eq!(task.execution_epoch, original.execution_epoch + 1);
        if expected_status == TaskStatus::Paused {
            assert_eq!(
                goal.pause_reason,
                Some(if control == Control::Restart {
                    GoalPauseReason::DaemonRestart
                } else {
                    GoalPauseReason::OperatorPaused
                })
            );
            if matches!(control, Control::Pause | Control::PauseAndResume) {
                assert!(matches!(control_result, Some(GoalResponse::Paused(_))));
            }
        }
    } else {
        assert_eq!(events.len(), 2, "{events:?}");
        let (core_error, terminal_reason) = match uncertainty {
            Uncertainty::None => {
                unreachable!("a settled operation cannot replace the committed pause")
            }
            Uncertainty::Pending => (
                concat!(
                    "core_error:Goal accounting is ",
                    "incomplete: an earlier Goal model call has not settled; ",
                    "no further Goal model call will be admitted"
                ),
                "accounting_outcome_unknown",
            ),
            Uncertainty::Missing => (
                concat!(
                    "core_error:Goal accounting is ",
                    "incomplete: usage was not reported for an earlier Goal model call; ",
                    "no further Goal model call will be admitted"
                ),
                "accounting_missing_or_invalid",
            ),
        };
        assert_eq!(events[0], core_error);
        assert_eq!(
            store
                .terminal_reason_for_session_goal(&task.id, &key.durable_id())
                .await
                .unwrap()
                .as_deref(),
            Some(terminal_reason)
        );
        assert!(events[1].starts_with("notice:"), "{events:?}");
        assert_ne!(events[1], "notice:PausedForReload");
    }
    if control == Control::PauseAndResume {
        let mut resumed = supervisor
            .submit(
                &source.snapshot().settings(),
                ingress,
                driver,
                GoalCommand::Resume { response: None },
            )
            .await
            .unwrap();
        assert!(matches!(resumed.response(), GoalResponse::Resumed(_)));
        let running = store
            .current_goal_for_session(&key.durable_id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(running.id, original.id);
        assert_eq!(running.execution_epoch, task.execution_epoch + 1);
        let scope = GoalExecutionScope::new(&running.id, key.durable_id(), running.execution_epoch)
            .unwrap();
        supervisor
            .launch_after_response(&source, &mut resumed)
            .await
            .unwrap();
        assert_eq!(
            timeout(Duration::from_secs(5), supervisor.drain(&scope))
                .await
                .unwrap()
                .unwrap(),
            zeroclaw_goal::GoalExecutionOutcome::Completed
        );
        assert_eq!(
            store
                .current_goal_for_session(&key.durable_id())
                .await
                .unwrap()
                .unwrap()
                .status,
            TaskStatus::Completed
        );
        assert_eq!(
            tracker.get_usage_totals_for_task(&original.id).unwrap().0,
            36
        );
        assert_eq!(observation.tool_admissions.load(Ordering::SeqCst), 2);
        assert_eq!(observation.tool_settlements.load(Ordering::SeqCst), 2);
        assert_eq!(gate.reached.load(Ordering::SeqCst), 1);
        assert_eq!(observation.operation_admissions.load(Ordering::SeqCst), 3);
    }
}

fn matrix_key() -> GoalSessionKey {
    GoalSessionKey::matrix("matrix_fixture_fenced_admission").unwrap()
}
fn zerocode_key() -> GoalSessionKey {
    GoalSessionKey::zero_code("fixture-session").unwrap()
}

macro_rules! fence_case {
    ($name:ident, $key:ident, $window:ident, $control:ident, $plain:expr, $uncertainty:ident) => {
        #[tokio::test]
        async fn $name() {
            run_case(
                $key(),
                Window::$window,
                Control::$control,
                $plain,
                Uncertainty::$uncertainty,
            )
            .await;
        }
    };
}
fence_case!(
    fenced_admission_matrix_answerless_resume,
    matrix_key,
    Parent,
    PauseAndResume,
    false,
    None
);
fence_case!(
    fenced_admission_zerocode_answerless_resume,
    zerocode_key,
    Parent,
    PauseAndResume,
    false,
    None
);
fence_case!(
    fenced_admission_matrix_pause,
    matrix_key,
    Parent,
    Pause,
    false,
    None
);
fence_case!(
    fenced_admission_zerocode_pause,
    zerocode_key,
    Parent,
    Pause,
    false,
    None
);
fence_case!(
    fenced_admission_matrix_restart,
    matrix_key,
    Parent,
    Restart,
    false,
    None
);
fence_case!(
    fenced_admission_zerocode_restart,
    zerocode_key,
    Parent,
    Restart,
    false,
    None
);
fence_case!(
    fenced_admission_matrix_restart_with_foreground_child,
    matrix_key,
    ForegroundChild,
    Restart,
    false,
    None
);
fence_case!(
    fenced_admission_zerocode_restart_with_foreground_child,
    zerocode_key,
    ForegroundChild,
    Restart,
    false,
    None
);
fence_case!(
    fenced_admission_matrix_verifier_restart,
    matrix_key,
    Verifier,
    Restart,
    false,
    None
);
fence_case!(
    fenced_admission_zerocode_verifier_restart,
    zerocode_key,
    Verifier,
    Restart,
    false,
    None
);
fence_case!(
    fenced_admission_matrix_restart_with_unsettled_usage,
    matrix_key,
    Parent,
    Restart,
    false,
    Pending
);
fence_case!(
    fenced_admission_zerocode_verifier_restart_with_missing_usage,
    zerocode_key,
    Verifier,
    Restart,
    false,
    Missing
);
fence_case!(
    fenced_admission_matrix_external_cancel,
    matrix_key,
    Parent,
    ExternalCancellation,
    false,
    None
);
fence_case!(
    fenced_admission_zerocode_external_cancel,
    zerocode_key,
    Parent,
    ExternalCancellation,
    false,
    None
);
fence_case!(
    fenced_admission_matrix_verifier,
    matrix_key,
    Verifier,
    Pause,
    false,
    None
);
fence_case!(
    fenced_admission_zerocode_verifier,
    zerocode_key,
    Verifier,
    Pause,
    false,
    None
);
fence_case!(
    fenced_admission_matrix_cancel,
    matrix_key,
    Parent,
    Cancel,
    false,
    None
);
fence_case!(
    fenced_admission_zerocode_cancel,
    zerocode_key,
    Parent,
    Cancel,
    false,
    None
);
fence_case!(
    fenced_admission_matrix_plain_error,
    matrix_key,
    Parent,
    Pause,
    true,
    None
);
fence_case!(
    fenced_admission_zerocode_plain_error,
    zerocode_key,
    Parent,
    Pause,
    true,
    None
);
fence_case!(
    fenced_admission_matrix_pending,
    matrix_key,
    Parent,
    Pause,
    false,
    Pending
);
fence_case!(
    fenced_admission_zerocode_pending,
    zerocode_key,
    Parent,
    Pause,
    false,
    Pending
);
fence_case!(
    fenced_admission_matrix_missing,
    matrix_key,
    Parent,
    Pause,
    false,
    Missing
);
fence_case!(
    fenced_admission_zerocode_missing,
    zerocode_key,
    Parent,
    Pause,
    false,
    Missing
);
